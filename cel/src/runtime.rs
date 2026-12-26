//! Per-evaluation runtime state: cooperative interruption, and budgets.
//!
//! Evaluation of a CEL expression is bounded by three independent mechanisms:
//!
//! - an [`Interrupt`] handle, set per evaluation on the [`Context`](crate::Context)
//!   with [`Context::set_interrupt`](crate::Context::set_interrupt), that is
//!   polled throughout the evaluation, see [below](#when-the-handle-is-polled);
//! - an iteration budget, configured on the [`Env`](crate::Env) through
//!   [`RuntimeOptions`], that caps the total number of comprehension iterations
//!   performed by a single evaluation, nested comprehensions included;
//! - an allocation budget, configured there too, that caps the memory a single
//!   evaluation allocates for the values it makes, see [below](#memory).
//!
//! When one trips, evaluation aborts with
//! [`ExecutionError::Interrupted`](crate::ExecutionError::Interrupted),
//! [`ExecutionError::IterationBudgetExceeded`](crate::ExecutionError::IterationBudgetExceeded) or
//! [`ExecutionError::AllocationBudgetExceeded`](crate::ExecutionError::AllocationBudgetExceeded).
//! Unlike ordinary CEL errors, these are never absorbed by `||`, `&&`, or
//! optional accessors: once tripped, the evaluation as a whole fails.
//!
//! # When the handle is polled
//!
//! - As evaluation starts: nothing is evaluated once the handle has tripped.
//! - On every iteration of a comprehension (`all`, `exists`, `map`, `filter`,
//!   ...).
//! - Ahead of every function call, and of every operator or literal that may
//!   have to go over the whole of a value to compare, copy or hash it: a
//!   string, a list or a map, but not a number.
//! - Before `||` and `&&` go on past an error on their left, which may hold
//!   copies of the values that caused it.
//! - Within the functions this crate provides whose work outgrows their
//!   arguments: `matches`, `distinct`, `join`, `replace`, `format` and those of
//!   [`Sets`](crate::extensions::Sets).
//!
//! An evaluation can then overrun by the time one such step takes, at most
//! about that of going over the values at hand once, or of sorting them; of
//! compiling a regex, whose compiled size is limited unless all it takes is to
//! search for literals; or of creating the largest list that
//! [`Lists`](crate::extensions::Lists) lets `lists.range` create. The values at
//! hand are those the evaluation is given, and those it makes of them, which can
//! be much larger.
//! A function of the application's own is one step too, unless it polls the
//! handle itself, with
//! [`FunctionContext::is_interrupted`](crate::FunctionContext::is_interrupted).
//! Tripping during the very last step goes unnoticed: its result is returned.
//! With an
//! [interrupt check frequency](RuntimeOptions::with_interrupt_check_frequency)
//! of `n`, an evaluation can overrun by up to `n` steps instead of one.
//!
//! The iteration budget is only charged for comprehension iterations. It
//! doesn't bound the work of the functions an expression calls: an interrupt
//! handle does.
//!
//! # Memory
//!
//! An expression can double the size of a string or a list at every step, so a
//! few dozen iterations are enough to run out of memory, and a few calls to
//! `replace` do without any. Neither the iteration budget nor an interrupt handle
//! prevents that: how much memory an evaluation uses until it's interrupted
//! depends on how soon that is.
//!
//! The allocation budget does: set one, with
//! [`RuntimeOptions::with_max_allocated_bytes`], to evaluate expressions, or
//! data, that you don't trust. It's checked ahead of copying a value,
//! concatenating two or making a list or a map. What a function returns is only
//! accounted for once it does: see there for what else can exceed the budget, and
//! by how much. It bounds nothing but memory: use it along with an interrupt
//! handle, not instead of one.
//!
//! # Compared with cel-go and cel-cpp
//!
//! The interrupt handle plays the part of the `context.Context` that cel-go's
//! `Program.ContextEval` takes, which is only checked while iterating
//! comprehensions; cel-cpp has no equivalent. The iteration budget is
//! cel-cpp's `comprehension_max_iterations`; cel-go has none, its closest
//! option being `cel.CostLimit`. Neither has an allocation budget. Each item
//! documents where it differs.

mod operations;

pub(crate) use operations::{AccumulatedList, AccumulatedMap};

use crate::common::types::{CelBytes, CelString, Kind};
use crate::common::value::{CowVal, Val};
use crate::{footprint, ExecutionError};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::time::{Duration, Instant};

/// A cancellation signal consulted by the interpreter during evaluation.
///
/// Implement this for whatever drives cancellation in your application: a
/// flag flipped from another thread, a deadline, a runtime's cancellation
/// token. It is polled throughout the evaluation, see
/// [`runtime`](self#when-the-handle-is-polled), and custom functions can poll
/// it through
/// [`FunctionContext::is_interrupted`](crate::FunctionContext::is_interrupted).
///
/// Implementations are provided for [`AtomicBool`], [`Deadline`], and any
/// `Fn() -> bool + Send + Sync` closure.
///
/// # Example
/// ```
/// use cel::{Context, Deadline, Env};
/// use std::sync::Arc;
/// use std::time::Duration;
///
/// let env = Arc::new(Env::stdlib());
/// let program = env.compile("[1, 2, 3].all(x, x > 0)").unwrap();
/// let deadline = Deadline::after(Duration::from_millis(50));
/// let mut ctx = Context::with_env(env);
/// ctx.set_interrupt(&deadline);
/// assert_eq!(program.execute(&ctx), Ok(true.into()));
/// ```
///
/// # Compared with cel-go and cel-cpp
///
/// cel-go cancels an evaluation through the `context.Context` passed to
/// `Program.ContextEval`, but only checks it in programs built with
/// `cel.InterruptCheckFrequency(n)`, for some `n > 0`: by default, a cancelled
/// context goes unnoticed. Here, setting a handle is what turns polling on.
/// cel-go also only checks it while iterating comprehensions, where here
/// function calls are interrupted too.
///
/// In cel-go, an interrupted comprehension evaluates to an ordinary error
/// value, which `||` and `&&` absorb like any other: with the context
/// cancelled, `list.all(x, x > 0) || true` is `true`. Here, an interruption
/// fails the whole evaluation with [`ExecutionError::Interrupted`]. cel-go's
/// error also carries the context's cause, as in `operation interrupted:
/// context canceled`, while [`ExecutionError::Interrupted`] doesn't say which
/// handle tripped.
///
/// cel-cpp has no way to cancel an evaluation.
pub trait Interrupt: Send + Sync {
    /// Returns `true` once evaluation should stop.
    fn is_interrupted(&self) -> bool;
}

impl Interrupt for AtomicBool {
    fn is_interrupted(&self) -> bool {
        self.load(Ordering::Relaxed)
    }
}

impl<F> Interrupt for F
where
    F: Fn() -> bool + Send + Sync,
{
    fn is_interrupted(&self) -> bool {
        self()
    }
}

/// An [`Interrupt`] that trips once a point in time has passed.
///
/// # Example
/// ```
/// use cel::Deadline;
/// use std::time::Duration;
///
/// let deadline = Deadline::after(Duration::from_secs(1));
/// ```
///
/// # Compared with cel-go and cel-cpp
///
/// This is cel-go's `context.WithDeadline`, or `context.WithTimeout`, passed
/// to `Program.ContextEval`, with the differences [`Interrupt`] lists. cel-cpp
/// has no equivalent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadline(Instant);

impl Deadline {
    /// A deadline that trips at the given instant.
    pub fn at(instant: Instant) -> Self {
        Deadline(instant)
    }

    /// A deadline that trips once `timeout` has elapsed from now.
    ///
    /// Saturates at the far future if `Instant::now() + timeout` would overflow.
    pub fn after(timeout: Duration) -> Self {
        let now = Instant::now();
        Deadline(
            now.checked_add(timeout)
                .unwrap_or(now + Duration::from_secs(u32::MAX as u64)),
        )
    }

    /// The instant at which this deadline trips.
    pub fn instant(&self) -> Instant {
        self.0
    }
}

impl Interrupt for Deadline {
    fn is_interrupted(&self) -> bool {
        Instant::now() >= self.0
    }
}

/// Runtime policy shared by every evaluation performed under an [`Env`](crate::Env).
///
/// # Example
/// ```
/// use cel::{Context, Env, ExecutionError, RuntimeOptions};
/// use std::sync::Arc;
///
/// let mut env = Env::stdlib();
/// env.set_options(RuntimeOptions::default().with_max_iterations(5));
/// let env = Arc::new(env);
/// let ctx = Context::with_env(env.clone());
///
/// let program = env.compile("[1, 2, 3].all(x, x > 0)").unwrap();
/// assert_eq!(program.execute(&ctx), Ok(true.into()));
///
/// let program = env.compile("[1, 2, 3, 4, 5, 6].all(x, x > 0)").unwrap();
/// assert_eq!(
///     program.execute(&ctx),
///     Err(ExecutionError::IterationBudgetExceeded { limit: 5 })
/// );
/// ```
///
/// # Compared with cel-go and cel-cpp
///
/// The name and the iteration budget come from cel-cpp's `cel::RuntimeOptions`.
/// cel-go sets its equivalents per program, as `cel.ProgramOption`s, rather
/// than on the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RuntimeOptions {
    max_iterations: u64,
    max_allocated_bytes: u64,
    interrupt_check_frequency: u64,
}

impl Default for RuntimeOptions {
    /// No budget of any kind, and the interrupt handle polled every time it can be.
    fn default() -> Self {
        RuntimeOptions {
            max_iterations: 0,
            max_allocated_bytes: 0,
            interrupt_check_frequency: 1,
        }
    }
}

impl RuntimeOptions {
    /// Caps the total number of comprehension iterations a single evaluation may
    /// perform, across all comprehensions in the expression, nested ones included.
    ///
    /// Zero, the default, means unlimited.
    ///
    /// # Compared with cel-go and cel-cpp
    ///
    /// This is cel-cpp's `comprehension_max_iterations`. Both charge an
    /// iteration as each element is fetched, before the loop condition, so the
    /// element that ends a short-circuiting `all` or `exists` counts too. They
    /// differ in two ways:
    ///
    /// - cel-cpp defaults to a budget of 10 000, where the default here is none;
    /// - cel-cpp fails once the count reaches the limit, so a limit of `n`
    ///   allows `n - 1` iterations, where here it allows `n`.
    ///
    /// cel-go has no iteration budget. Its closest option, `cel.CostLimit`,
    /// charges every operation an evaluation performs, not only iterations, so
    /// its limits don't carry over.
    pub fn with_max_iterations(mut self, max_iterations: u64) -> Self {
        self.max_iterations = max_iterations;
        self
    }

    /// Caps the memory a single evaluation may allocate for the values it makes,
    /// in bytes, its result included.
    ///
    /// Zero, the default, means unlimited.
    ///
    /// Each value is accounted for as it's made, whether by copying another or
    /// anew, and stays so once it's dropped. The budget is then an upper bound
    /// for the memory in use at any time, which may never get close to it: as
    /// `list.all(x, x != '')` goes over a list of strings, it copies each in turn.
    /// The values bound to the [`Context`](crate::Context) aren't accounted for,
    /// only the copies made of them.
    ///
    /// ```
    /// use cel::{Context, Env, ExecutionError, RuntimeOptions};
    /// use std::sync::Arc;
    ///
    /// let mut env = Env::stdlib();
    /// env.set_options(RuntimeOptions::default().with_max_allocated_bytes(1 << 20));
    /// let env = Arc::new(env);
    ///
    /// // Each `map` doubles the length of the string: this one would be 16 GiB.
    /// let program = env
    ///     .compile(&format!("['0123456789abcdef']{}", ".map(s, s + s)".repeat(30)))
    ///     .unwrap();
    /// assert_eq!(
    ///     program.execute(&Context::with_env(env)),
    ///     Err(ExecutionError::AllocationBudgetExceeded { limit: 1 << 20 })
    /// );
    /// ```
    ///
    /// # Accuracy
    ///
    /// Sizes are estimates, which may change from one version to the next: leave
    /// room for them. They leave out what the allocator adds, what growing a
    /// buffer has to spare, and the interpreter's own state, whose size depends
    /// on that of the expression. Numbers, and other values as small, only count
    /// as elements of a list or a map.
    ///
    /// The interpreter checks the budget ahead of copying a value, concatenating
    /// two strings or lists, or making a list or a map, and so do the functions of
    /// [`extensions`](crate::extensions) whose result can outgrow their arguments,
    /// as they go: `join`, `replace`, `split`, `format` and `lists.range`. What it
    /// can't tell the size of ahead of time is accounted for right after it's made,
    /// and can exceed the budget by as much before the evaluation fails:
    ///
    /// - the result of any other function, or of an operator or a lookup that a
    ///   type of the application's own implements, or a variable that a
    ///   [`VariableResolver`](crate::context::VariableResolver) makes;
    /// - the fields a struct type sets by default;
    /// - the copies of its operands that an error holds.
    ///
    /// Threads that share an evaluation, as a function may start, can each exceed
    /// it so. What a function allocates but doesn't return isn't accounted for.
    /// Neither is what a value of a type of the application's own holds, but for
    /// the size of its Rust type.
    ///
    /// # Compared with cel-go and cel-cpp
    ///
    /// Neither has an equivalent. cel-go's `cel.CostLimit` charges
    /// concatenations by the size of their operands, along with the time that
    /// everything else takes, which bounds memory indirectly.
    pub fn with_max_allocated_bytes(mut self, max_allocated_bytes: u64) -> Self {
        self.max_allocated_bytes = max_allocated_bytes;
        self
    }

    /// Polls the [`Interrupt`] handle every `frequency` steps of the
    /// evaluation: comprehension iterations, function calls, and the operators
    /// and literals that [`runtime`](self#when-the-handle-is-polled) lists.
    ///
    /// The default is one, polling at every step. Zero is clamped to one:
    /// setting a frequency never disables interruption. Whatever the frequency,
    /// the handle is polled as evaluation starts, and by the functions that
    /// poll it as they work.
    ///
    /// # Compared with cel-go and cel-cpp
    ///
    /// This is cel-go's `cel.InterruptCheckFrequency`, except that there zero,
    /// the default, turns interruption off. Here, setting a handle is what turns
    /// polling on, so zero is clamped instead. cel-go only counts iterations,
    /// and polls after each iteration's step, rather than before the iteration.
    /// In both, the count is kept across the whole evaluation.
    ///
    /// cel-cpp has no interrupt to poll.
    pub fn with_interrupt_check_frequency(mut self, frequency: u64) -> Self {
        self.interrupt_check_frequency = frequency.max(1);
        self
    }

    /// The iteration budget, zero meaning unlimited.
    pub fn max_iterations(&self) -> u64 {
        self.max_iterations
    }

    /// The allocation budget in bytes, zero meaning unlimited.
    pub fn max_allocated_bytes(&self) -> u64 {
        self.max_allocated_bytes
    }

    /// Whether there is a budget of any kind to enforce.
    pub(crate) fn has_budget(&self) -> bool {
        self.max_iterations > 0 || self.max_allocated_bytes > 0
    }

    /// How many steps run between polls of the interrupt handle, see
    /// [`with_interrupt_check_frequency`](Self::with_interrupt_check_frequency).
    pub fn interrupt_check_frequency(&self) -> u64 {
        self.interrupt_check_frequency
    }
}

const ABORT_NONE: u8 = 0;
const ABORT_ITERATIONS: u8 = 1;
const ABORT_ALLOCATIONS: u8 = 2;
const ABORT_INTERRUPTED: u8 = 3;

/// Per-evaluation state, created by the outermost evaluation entry point and
/// shared by every nested scope and re-entrant call underneath it.
///
/// This type is opaque: it is managed entirely by the interpreter and exposes
/// no public API. It is only nameable so that it may appear as a field of
/// [`Context::Child`](crate::Context::Child).
///
/// Counters are atomics rather than `Cell`s only so that `Context` stays `Sync`;
/// evaluation itself is single-threaded, so relaxed ordering is sufficient.
pub struct Frame<'a> {
    interrupt: Option<&'a dyn Interrupt>,
    max_iterations: u64,
    max_allocated_bytes: u64,
    check_frequency: u64,
    iterations: AtomicU64,
    allocated_bytes: AtomicU64,
    polls: AtomicU64,
    abort: AtomicU8,
}

impl<'a> Frame<'a> {
    pub(crate) fn new(options: &RuntimeOptions, interrupt: Option<&'a dyn Interrupt>) -> Self {
        Frame {
            interrupt,
            max_iterations: options.max_iterations,
            max_allocated_bytes: options.max_allocated_bytes,
            check_frequency: options.interrupt_check_frequency.max(1),
            iterations: AtomicU64::new(0),
            allocated_bytes: AtomicU64::new(0),
            polls: AtomicU64::new(0),
            abort: AtomicU8::new(ABORT_NONE),
        }
    }

    /// Whether there is a handle to poll: a frame may only have a budget to
    /// enforce, which [`tick`](Self::tick) and [`finish`](Self::finish) do.
    #[inline]
    fn has_interrupt(&self) -> bool {
        self.interrupt.is_some()
    }

    /// Whether there is an allocation budget to enforce.
    #[inline]
    fn has_allocation_budget(&self) -> bool {
        self.max_allocated_bytes > 0
    }

    /// Accounts for `bytes` about to be allocated, or that just were.
    ///
    /// Once an abort has been recorded, every subsequent call fails immediately.
    fn allocate(&self, bytes: u64) -> Result<(), ExecutionError> {
        if let Some(err) = self.abort_error() {
            return Err(err);
        }
        let mut allocated = self.allocated_bytes.load(Ordering::Relaxed);
        loop {
            let total = match allocated.checked_add(bytes) {
                Some(total) if total <= self.max_allocated_bytes => total,
                _ => return Err(self.out_of_memory()),
            };
            // Threads that share the frame may be allocating too.
            match self.allocated_bytes.compare_exchange_weak(
                allocated,
                total,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => allocated = actual,
            }
        }
    }

    /// Gives back `bytes` that were [`allocate`](Self::allocate)d, but not needed.
    fn release(&self, bytes: u64) {
        self.allocated_bytes.fetch_sub(bytes, Ordering::Relaxed);
    }

    /// Records that the allocation budget was exceeded.
    fn out_of_memory(&self) -> ExecutionError {
        self.record(ABORT_ALLOCATIONS);
        self.abort_error().expect("abort was just recorded")
    }

    /// Accounts for one comprehension iteration: enforces the budget and polls
    /// the interrupt handle at the configured frequency.
    ///
    /// Once an abort has been recorded, every subsequent call fails immediately.
    #[inline]
    fn tick(&self) -> Result<(), ExecutionError> {
        if let Some(err) = self.abort_error() {
            return Err(err);
        }
        let iterations = self.iterations.fetch_add(1, Ordering::Relaxed) + 1;
        if self.max_iterations > 0 && iterations > self.max_iterations {
            self.record(ABORT_ITERATIONS);
            return Err(self.abort_error().expect("abort was just recorded"));
        }
        self.poll_at_frequency()
    }

    /// Polls the interrupt handle at the configured frequency, ahead of a step
    /// that isn't an iteration, and so isn't charged to the budget.
    ///
    /// Once an abort has been recorded, every subsequent call fails immediately.
    #[inline(never)]
    fn poll(&self) -> Result<(), ExecutionError> {
        if let Some(err) = self.abort_error() {
            return Err(err);
        }
        self.poll_at_frequency()
    }

    /// As [`poll`](Self::poll), but whatever the configured frequency.
    pub(crate) fn poll_now(&self) -> Result<(), ExecutionError> {
        if let Some(err) = self.abort_error() {
            return Err(err);
        }
        if self.observe_interrupt() {
            return Err(ExecutionError::Interrupted);
        }
        Ok(())
    }

    #[inline]
    fn poll_at_frequency(&self) -> Result<(), ExecutionError> {
        if let Some(interrupt) = self.interrupt {
            let polls = self.polls.fetch_add(1, Ordering::Relaxed) + 1;
            if polls % self.check_frequency == 0 && interrupt.is_interrupted() {
                self.record(ABORT_INTERRUPTED);
                return Err(ExecutionError::Interrupted);
            }
        }
        Ok(())
    }

    /// Polls the interrupt handle directly, bypassing the frequency gate.
    ///
    /// Observing an interrupt is sticky: the evaluation will fail with
    /// [`ExecutionError::Interrupted`] even if the caller goes on to return a value.
    pub(crate) fn observe_interrupt(&self) -> bool {
        if self.abort.load(Ordering::Relaxed) == ABORT_INTERRUPTED {
            return true;
        }
        match self.interrupt {
            Some(interrupt) if interrupt.is_interrupted() => {
                self.record(ABORT_INTERRUPTED);
                true
            }
            _ => false,
        }
    }

    /// Replaces a result with the recorded abort, if any.
    ///
    /// This is the backstop guaranteeing an abort surfaces even if the error
    /// value was swallowed somewhere along the way.
    pub(crate) fn finish<T>(&self, result: Result<T, ExecutionError>) -> Result<T, ExecutionError> {
        match self.abort_error() {
            Some(err) => Err(err),
            None => result,
        }
    }

    /// Records an abort. An interrupt always wins over a budget overrun, since
    /// the embedder asked for it explicitly.
    fn record(&self, abort: u8) {
        if abort == ABORT_INTERRUPTED {
            self.abort.store(ABORT_INTERRUPTED, Ordering::Relaxed);
        } else {
            let _ = self.abort.compare_exchange(
                ABORT_NONE,
                abort,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
    }

    fn abort_error(&self) -> Option<ExecutionError> {
        match self.abort.load(Ordering::Relaxed) {
            ABORT_INTERRUPTED => Some(ExecutionError::Interrupted),
            ABORT_ITERATIONS => Some(ExecutionError::IterationBudgetExceeded {
                limit: self.max_iterations,
            }),
            ABORT_ALLOCATIONS => Some(ExecutionError::AllocationBudgetExceeded {
                limit: self.max_allocated_bytes,
            }),
            _ => None,
        }
    }
}

/// Whether all values of `kind` are of about the same size, so that copying or
/// comparing any of them takes about the same time.
fn is_fixed_size(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Boolean
            | Kind::Int
            | Kind::UInt
            | Kind::Double
            | Kind::NullType
            | Kind::Duration
            | Kind::Timestamp
    )
}

/// A `Copy` handle to the active evaluation's [`Frame`], if any.
///
/// The interpreter resolves the frame once at evaluation entry and threads this
/// handle down. Most evaluations have no interrupt handle, so each method
/// inlines down to checking whether one is present and keeps the rest out of
/// line.
#[derive(Clone, Copy, Default)]
pub(crate) struct Limits<'a> {
    frame: Option<&'a Frame<'a>>,
}

impl<'a> Limits<'a> {
    /// A handle to `frame`, if there is one.
    #[inline(always)]
    pub(crate) fn new(frame: Option<&'a Frame<'a>>) -> Self {
        Self { frame }
    }

    /// A [`Poller`] for an interruptible built-in called under these limits.
    #[inline(always)]
    pub(crate) fn poller(self) -> Poller<'a> {
        Poller::new(self.frame)
    }

    /// Accounts for one comprehension iteration.
    #[inline(always)]
    pub(crate) fn tick(self) -> Result<(), ExecutionError> {
        match self.frame {
            Some(frame) => frame.tick(),
            None => Ok(()),
        }
    }

    /// Polls the interrupt handle, if there is one: called ahead of each
    /// function call, once its arguments are evaluated.
    #[inline(always)]
    pub(crate) fn poll(self) -> Result<(), ExecutionError> {
        match self.frame {
            Some(frame) if frame.has_interrupt() => frame.poll(),
            _ => Ok(()),
        }
    }

    /// Polls ahead of an operation that may take a pass over `value` to copy,
    /// compare, or hash it, unless `value` is of a fixed-size kind.
    #[inline(always)]
    pub(crate) fn poll_val(self, value: &CowVal<'_, '_>) -> Result<(), ExecutionError> {
        match self.frame {
            Some(frame) if frame.has_interrupt() => poll_val_if_variable(frame, value),
            _ => Ok(()),
        }
    }

    /// Polls ahead of a binary operation that may take a pass over `lhs` or
    /// `rhs`, unless both are of fixed-size kinds.
    ///
    /// To be called once both operands are evaluated: a chain of `+` evaluates
    /// its innermost operands first, so polling any earlier would do all the
    /// polling ahead of all the work.
    #[inline(always)]
    pub(crate) fn poll_pair(
        self,
        lhs: &CowVal<'_, '_>,
        rhs: &CowVal<'_, '_>,
    ) -> Result<(), ExecutionError> {
        match self.frame {
            Some(frame) if frame.has_interrupt() => poll_pair_if_variable(frame, lhs, rhs),
            _ => Ok(()),
        }
    }

    /// Polls when evaluation is to go on past `result`, if that's an error: it
    /// may hold copies of the operands of the operator that failed, whatever
    /// their size, which making it took a pass over.
    #[inline(always)]
    pub(crate) fn poll_after_error<T>(
        self,
        result: &Result<T, ExecutionError>,
    ) -> Result<(), ExecutionError> {
        match result {
            Ok(_) => Ok(()),
            Err(error) => self.poll_past_error(error),
        }
    }

    /// Polls ahead of going on past `error`, and accounts for the copies it
    /// holds, out of the way of evaluations that have none.
    #[cold]
    #[inline(never)]
    pub(crate) fn poll_past_error(self, error: &ExecutionError) -> Result<(), ExecutionError> {
        self.poll()?;
        self.allocate_error(error)
    }

    /// Accounts for `bytes` to be allocated, only working them out if there is a
    /// budget.
    #[inline(always)]
    fn allocate(self, bytes: impl FnOnce() -> u64) -> Result<(), ExecutionError> {
        match self.frame {
            Some(frame) if frame.has_allocation_budget() => allocate_in(frame, bytes),
            _ => Ok(()),
        }
    }
}

#[inline(never)]
fn allocate_in(frame: &Frame<'_>, bytes: impl FnOnce() -> u64) -> Result<(), ExecutionError> {
    frame.allocate(bytes())
}

#[inline(never)]
fn poll_val_if_variable(frame: &Frame<'_>, value: &CowVal<'_, '_>) -> Result<(), ExecutionError> {
    if is_fixed_size(value.get_type().kind()) {
        return Ok(());
    }
    frame.poll()
}

#[inline(never)]
fn poll_pair_if_variable(
    frame: &Frame<'_>,
    lhs: &CowVal<'_, '_>,
    rhs: &CowVal<'_, '_>,
) -> Result<(), ExecutionError> {
    if is_fixed_size(lhs.get_type().kind()) && is_fixed_size(rhs.get_type().kind()) {
        return Ok(());
    }
    frame.poll()
}

/// Lets one call of a built-in poll the interrupt handle while it works, for
/// the built-ins whose work outgrows their arguments: comparing every element
/// of a list to every other, say.
///
/// It also lets the built-in find out, as it goes, that the allocation budget
/// has no room for its result: see [`reserve`](Self::reserve).
///
/// The built-in counts its steps, and the handle is polled every
/// [`STEPS_PER_POLL`](Self::STEPS_PER_POLL) of them. They aren't charged to
/// the iteration budget.
pub(crate) struct Poller<'a> {
    /// The frame whose handle to poll, if it has one.
    frame: Option<&'a Frame<'a>>,
    /// The steps taken since the handle was last polled.
    steps: usize,
    /// The frame whose allocation budget to check, if it has one.
    budget: Option<&'a Frame<'a>>,
    /// The bytes the call has reserved so far.
    reserved: u64,
}

impl<'a> Poller<'a> {
    /// Steps are in the order of a few nanoseconds, where reading the clock,
    /// as a [`Deadline`] does, takes tens of them.
    const STEPS_PER_POLL: usize = 1024;

    /// How many bytes are copied or compared in about the time of one step.
    const BYTES_PER_STEP: usize = 64;

    /// A poller for a call made within `frame`, if there is one.
    pub(crate) fn new(frame: Option<&'a Frame<'a>>) -> Self {
        Poller {
            frame: frame.filter(|frame| frame.has_interrupt()),
            steps: 0,
            budget: frame.filter(|frame| frame.has_allocation_budget()),
            reserved: 0,
        }
    }

    /// Whether there is a handle to poll.
    pub(crate) fn has_interrupt(&self) -> bool {
        self.frame.is_some()
    }

    /// Whether there is an allocation budget to check.
    pub(crate) fn has_allocation_budget(&self) -> bool {
        self.budget.is_some()
    }

    /// Whether there is nothing to poll, and no budget to check. A built-in is
    /// then free to do its work in one go, when that's faster than in steps.
    pub(crate) fn is_unlimited(&self) -> bool {
        self.frame.is_none() && self.budget.is_none()
    }

    /// Accounts for `bytes` more, ahead of allocating them for the call's result.
    ///
    /// They are for the length of the call: once it returns,
    /// [`settle`](Self::settle) has its result accounted for in their place.
    ///
    /// # Errors
    ///
    /// Fails with [`ExecutionError::AllocationBudgetExceeded`] when there's no
    /// room: the built-in should return it at once.
    #[inline]
    pub(crate) fn reserve(&mut self, bytes: u64) -> Result<(), ExecutionError> {
        let Some(frame) = self.budget else {
            return Ok(());
        };
        frame.allocate(bytes)?;
        self.reserved += bytes;
        Ok(())
    }

    /// Accounts for `result`, what the call returned, in place of what it
    /// [`reserve`](Self::reserve)d: at no time is it not accounted for, which
    /// threads that share the frame could take for room.
    pub(crate) fn settle(
        self,
        result: &Result<CowVal<'_, '_>, ExecutionError>,
    ) -> Result<(), ExecutionError> {
        let Some(frame) = self.budget else {
            return Ok(());
        };
        let made = match result {
            Ok(CowVal::Owned(value)) => footprint::of_copy(value.as_ref()),
            _ => 0,
        };
        match made.checked_sub(self.reserved) {
            Some(more) => frame.allocate(more),
            None => {
                frame.release(self.reserved - made);
                Ok(())
            }
        }
    }

    /// Accounts for `steps` more steps, each about as costly as comparing two
    /// ints, and polls the handle if it's due.
    ///
    /// # Errors
    ///
    /// Fails with [`ExecutionError::Interrupted`] once the handle has tripped:
    /// the built-in should return it at once.
    #[inline]
    pub(crate) fn advance(&mut self, steps: usize) -> Result<(), ExecutionError> {
        let Some(frame) = self.frame else {
            return Ok(());
        };
        self.steps = self.steps.saturating_add(steps);
        if self.steps < Self::STEPS_PER_POLL {
            return Ok(());
        }
        self.steps = 0;
        frame.poll_now()
    }

    /// Accounts for copying or comparing `len` bytes, and polls the handle if
    /// it's due.
    ///
    /// # Errors
    ///
    /// Fails as [`advance`](Self::advance) does.
    #[inline]
    pub(crate) fn advance_bytes(&mut self, len: usize) -> Result<(), ExecutionError> {
        if self.frame.is_none() {
            return Ok(());
        }
        self.advance(Self::steps_over(len))
    }

    /// Polls the handle, whatever the steps taken: for a built-in to go from one
    /// long step to the next.
    ///
    /// # Errors
    ///
    /// Fails as [`advance`](Self::advance) does.
    #[cfg(feature = "regex")]
    pub(crate) fn poll(&mut self) -> Result<(), ExecutionError> {
        self.advance(Self::STEPS_PER_POLL)
    }

    /// Whether any value in `values` equals `target`, polling the handle in
    /// proportion to the cost of comparing `target`.
    ///
    /// # Errors
    ///
    /// Fails as [`advance`](Self::advance) does.
    pub(crate) fn any_equal<'b, 'v: 'b>(
        &mut self,
        values: impl IntoIterator<Item = &'b (dyn Val + 'v)>,
        target: &dyn Val,
    ) -> Result<bool, ExecutionError> {
        let steps = self.steps_to_compare(target);
        for value in values {
            self.advance(steps)?;
            if target.equals(value) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The steps it takes to copy or compare `len` bytes: at least one.
    fn steps_over(len: usize) -> usize {
        (len / Self::BYTES_PER_STEP).saturating_add(1)
    }

    /// The most steps it takes to compare `val` to any other value: none if
    /// there is no handle to poll, as there is no point in finding out.
    fn steps_to_compare(&self, val: &dyn Val) -> usize {
        if !self.has_interrupt() {
            0
        } else if is_fixed_size(val.get_type().kind()) {
            1
        } else if let Some(string) = val.downcast_ref::<CelString>() {
            Self::steps_over(string.inner().len())
        } else if let Some(bytes) = val.downcast_ref::<CelBytes>() {
            Self::steps_over(bytes.inner().len())
        } else {
            // Finding out how much a list or a map holds takes going over it:
            // poll ahead of each comparison instead.
            Self::STEPS_PER_POLL
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::ast::{operators, CallExpr, Expr, ListExpr};
    use crate::common::types::{CelBool, CelDouble, CelInt, CelList, CelNull, CelUInt};
    #[cfg(feature = "chrono")]
    use crate::common::types::{CelDuration, CelTimestamp};
    use crate::{
        Context, Env, ExecutionError, Expression, FunctionContext, Program, ResolveResult, Value,
    };
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    fn budgeted(max_iterations: u64) -> Context<'static, 'static> {
        let mut env = Env::stdlib();
        env.set_options(RuntimeOptions::default().with_max_iterations(max_iterations));
        Context::with_env(Arc::new(env))
    }

    fn run(ctx: &Context, src: &str) -> ResolveResult {
        Program::compile(src).expect("must parse").execute(ctx)
    }

    fn run_optional(ctx: &Context, src: &str) -> ResolveResult {
        let expr = crate::parser::Parser::new()
            .enable_optional_syntax(true)
            .parse(src)
            .expect("must parse");
        ctx.resolve(&expr)
    }

    fn budget_exceeded(limit: u64) -> ResolveResult {
        Err(ExecutionError::IterationBudgetExceeded { limit })
    }

    #[test]
    fn budget_off_by_default() {
        let ctx = Context::default();
        assert_eq!(ctx.env().options().max_iterations(), 0);
        assert_eq!(ctx.env().options().interrupt_check_frequency(), 1);
        let list: Vec<i64> = (0..20_000).collect();
        let mut ctx = Context::default();
        ctx.add_variable("list", list).unwrap();
        assert_eq!(run(&ctx, "list.all(x, x >= 0)"), Ok(true.into()));
    }

    #[test]
    fn zero_frequency_clamps_to_one() {
        let options = RuntimeOptions::default().with_interrupt_check_frequency(0);
        assert_eq!(options.interrupt_check_frequency(), 1);
    }

    #[test]
    fn budget_trips_at_limit() {
        let ctx = budgeted(3);
        assert_eq!(run(&ctx, "[1, 2, 3].all(x, x > 0)"), Ok(true.into()));
        assert_eq!(run(&ctx, "[1, 2, 3, 4].all(x, x > 0)"), budget_exceeded(3));
    }

    #[test]
    fn budget_is_global_across_nested_comprehensions() {
        // 2 outer + 2 * 2 inner = 6 iterations
        let ctx = budgeted(6);
        assert_eq!(
            run(&ctx, "[1, 2].all(x, [1, 2].all(y, y > 0))"),
            Ok(true.into())
        );
        let ctx = budgeted(5);
        assert_eq!(
            run(&ctx, "[1, 2].all(x, [1, 2].all(y, y > 0))"),
            budget_exceeded(5)
        );
    }

    #[test]
    fn budget_is_global_across_sibling_comprehensions() {
        let ctx = budgeted(4);
        assert_eq!(
            run(&ctx, "[1, 2].all(x, x > 0) && [1, 2].all(x, x > 0)"),
            Ok(true.into())
        );
        let ctx = budgeted(3);
        assert_eq!(
            run(&ctx, "[1, 2].all(x, x > 0) && [1, 2].all(x, x > 0)"),
            budget_exceeded(3)
        );
    }

    #[test]
    fn budget_counts_map_and_filter() {
        let ctx = budgeted(3);
        for src in [
            "[1, 2, 3].map(x, x)",
            "[1, 2, 3].filter(x, x > 0)",
            "[1, 2, 3].map(x, x > 0, x)",
        ] {
            assert!(run(&ctx, src).is_ok(), "{src}");
        }
        for src in [
            "[1, 2, 3, 4].map(x, x)",
            "[1, 2, 3, 4].filter(x, x > 0)",
            "[1, 2, 3, 4].map(x, x > 0, x)",
        ] {
            assert_eq!(run(&ctx, src), budget_exceeded(3), "{src}");
        }
    }

    #[test]
    fn budget_counts_map_around_nested_comprehensions() {
        // 2 outer `map` + 2 * 2 inner `all` = 6 iterations
        let ctx = budgeted(6);
        assert!(run(&ctx, "[1, 2].map(x, [1, 2].all(y, y > 0))").is_ok());
        let ctx = budgeted(5);
        assert_eq!(
            run(&ctx, "[1, 2].map(x, [1, 2].all(y, y > 0))"),
            budget_exceeded(5)
        );
    }

    #[test]
    fn budget_stops_counting_once_all_or_exists_is_decided() {
        // The first element decides both: the loop ticks for the second, whose
        // `loop_cond` stops it, and never reaches the last two.
        let ctx = budgeted(2);
        assert_eq!(run(&ctx, "[1, 2, 3, 4].all(x, x < 0)"), Ok(false.into()));
        assert_eq!(run(&ctx, "[1, 2, 3, 4].exists(x, x > 0)"), Ok(true.into()));
    }

    #[test]
    fn budget_is_per_evaluation() {
        let ctx = budgeted(3);
        for _ in 0..5 {
            assert_eq!(run(&ctx, "[1, 2, 3].all(x, x > 0)"), Ok(true.into()));
        }
    }

    #[test]
    fn budget_is_not_absorbed_by_logical_or() {
        let ctx = budgeted(1);
        assert_eq!(
            run(&ctx, "[1, 2].all(x, x > 0) || true"),
            budget_exceeded(1)
        );
        assert_eq!(
            run(&ctx, "false || [1, 2].all(x, x > 0)"),
            budget_exceeded(1)
        );
    }

    #[test]
    fn budget_is_not_absorbed_by_logical_and() {
        let ctx = budgeted(1);
        assert_eq!(
            run(&ctx, "[1, 2].all(x, x > 0) && false"),
            budget_exceeded(1)
        );
        assert_eq!(
            run(&ctx, "true && [1, 2].all(x, x > 0)"),
            budget_exceeded(1)
        );
    }

    #[test]
    fn budget_is_not_absorbed_by_all_macro_predicate() {
        // `all` wraps its predicate in @not_strictly_false, which turns errors into `true`.
        let ctx = budgeted(2);
        assert_eq!(
            run(&ctx, "[1].all(x, [1, 2].all(y, y > 0))"),
            budget_exceeded(2)
        );
    }

    #[test]
    fn budget_is_not_absorbed_by_optional_accessors() {
        let ctx = budgeted(1);
        assert_eq!(
            run_optional(&ctx, "{'a': 1}[?'a'].orValue([1, 2].all(x, x > 0))"),
            budget_exceeded(1)
        );
        assert_eq!(
            run_optional(&ctx, "[[1, 2].all(x, x > 0)][?0].hasValue()"),
            budget_exceeded(1)
        );
        assert_eq!(
            run_optional(&ctx, "{'a': [1, 2].all(x, x > 0)}.?a.hasValue()"),
            budget_exceeded(1)
        );
    }

    #[test]
    fn budget_is_not_absorbed_by_ternary() {
        let ctx = budgeted(1);
        assert_eq!(
            run(&ctx, "[1, 2].all(x, x > 0) ? 1 : 2"),
            budget_exceeded(1)
        );
    }

    #[test]
    fn budget_is_shared_with_reentrant_function_calls() {
        fn reenter(ftx: &FunctionContext) -> ResolveResult {
            let program = Program::compile("[1, 2, 3].all(x, x > 0)").unwrap();
            program.execute(ftx.ptx)
        }
        let mut ctx = budgeted(4);
        ctx.add_function("reenter", reenter).unwrap();
        // 2 outer iterations, each re-entering for 3 more: 8 > 4.
        assert_eq!(run(&ctx, "[1, 2].all(x, reenter())"), budget_exceeded(4));
        // A single nested execute fits: 1 + 3 = 4.
        assert_eq!(run(&ctx, "[1].all(x, reenter())"), Ok(true.into()));
    }

    #[test]
    fn nested_execute_cannot_discard_the_abort() {
        fn swallow(ftx: &FunctionContext) -> ResolveResult {
            let program = Program::compile("[1, 2, 3].all(x, x > 0)").unwrap();
            let _ = program.execute(ftx.ptx);
            Ok(Value::Bool(true))
        }
        let mut ctx = budgeted(2);
        ctx.add_function("swallow", swallow).unwrap();
        assert_eq!(run(&ctx, "swallow()"), budget_exceeded(2));
    }

    #[test]
    fn context_resolve_is_budgeted() {
        let ctx = budgeted(1);
        let program = Program::compile("[1, 2].all(x, x > 0)").unwrap();
        assert_eq!(ctx.resolve(program.expression()), budget_exceeded(1));
    }

    fn allocating(max_allocated_bytes: u64) -> Context<'static, 'static> {
        let mut env = Env::stdlib();
        env.set_options(RuntimeOptions::default().with_max_allocated_bytes(max_allocated_bytes));
        Context::with_env(Arc::new(env))
    }

    fn allocation_exceeded(limit: u64) -> ResolveResult {
        Err(ExecutionError::AllocationBudgetExceeded { limit })
    }

    #[test]
    fn allocations_are_unlimited_by_default() {
        let ctx = Context::default();
        assert_eq!(ctx.env().options().max_allocated_bytes(), 0);
        let doubled = format!("size(['a']{}[0])", ".map(s, s + s)".repeat(20));
        assert_eq!(run(&ctx, &doubled), Ok((1 << 20).into()));
    }

    #[test]
    fn allocation_budget_stops_exponential_growth() {
        // 2^60 bytes, in 60 iterations.
        let strings = format!("['a']{}", ".map(s, s + s)".repeat(60));
        let lists = format!("[[1]]{}", ".map(l, l + l)".repeat(60));
        let nested = format!("[1]{}", ".map(l, [l, l])".repeat(60));
        for limit in [1, 1 << 10, 1 << 20] {
            let ctx = allocating(limit);
            for src in [&strings, &lists, &nested] {
                assert_eq!(run(&ctx, src), allocation_exceeded(limit), "{src}");
            }
        }
    }

    /// The smallest allocation budget `src` evaluates within, in copies of `s`, a
    /// string of 1 MiB. The function `make` returns one, and so does the
    /// variables `made` and `made.elsewhere`, which are resolved anew each time.
    fn copies_of_s(src: &str) -> u64 {
        const MIB: u64 = 1 << 20;
        struct Maker;
        impl crate::context::VariableResolver for Maker {
            fn resolve<'b>(&'b self, name: &str) -> Option<CowVal<'b, 'b>> {
                matches!(name, "made" | "made.elsewhere")
                    .then(|| CowVal::owned(CelString::from("a".repeat(MIB as usize))))
            }
        }
        let fits = |limit: u64| {
            let mut ctx = allocating(limit);
            ctx.add_variable_from_value("s", "a".repeat(MIB as usize));
            ctx.add_function("make", || "a".repeat(MIB as usize))
                .unwrap();
            ctx.set_variable_resolver(&Maker);
            let expr = crate::parser::Parser::new()
                .enable_optional_syntax(true)
                .parse(src)
                .unwrap();
            match ctx.resolve(&expr) {
                Ok(_) => true,
                result => {
                    assert_eq!(result, allocation_exceeded(limit), "{src}");
                    false
                }
            }
        };
        // Everything but the copies takes much less than one.
        (0..16)
            .find(|copies| fits(copies * MIB + MIB / 2))
            .unwrap_or_else(|| panic!("{src} takes more than 16 copies"))
    }

    #[test]
    fn allocation_budget_accounts_for_every_copy() {
        for (src, copies) in [
            // Nothing is copied to be looked at...
            ("size(s)", 0),
            ("s == s && s >= s && s in {'a': 1} || true", 0),
            ("size(dyn(s))", 0),
            ("true ? size(s) : size(s + s)", 0),
            // ...but is to be the result,
            ("s", 1),
            ("[s]", 2),
            // to be put in a list, a map or an optional,
            ("size([s, s, s])", 3),
            ("size([?optional.none(), s])", 1),
            ("size({'a': s, 'b': s})", 2),
            ("size({s: 1})", 1),
            ("{'a': s}.?a.hasValue()", 1),
            ("size(optional.of(s).or(optional.none()).value()) > 0", 1),
            ("size(optional.of(s).orValue('')) > 0", 1),
            ("size(optional.none().orValue(s + '')) > 0", 1),
            // to be bound to a variable,
            ("[s].all(x, true)", 2),
            ("[s, s].exists(x, false)", 4),
            ("{s: s}.all(k, true)", 3),
            // to be concatenated,
            ("size(s + s)", 2),
            ("size([s] + [s])", 4),
            ("size(b'' + bytes(s))", 2),
            // and in an error that evaluation goes on past.
            ("1 - s == 1 || true", 1),
            ("1 - s == 1 || 1 - s == 1 || true", 2),
            // `[s]`, `x`, `[x]`, and its element once more to add it.
            ("size([s].map(x, x))", 4),
            ("size([s].filter(x, false))", 2),
            // What is made elsewhere counts too, each time it is.
            ("size(make())", 1),
            ("size([make(), make()])", 2),
            ("size(made)", 1),
            ("size([made, made])", 2),
            ("size(made.elsewhere)", 1),
            // What is handed back was accounted for already.
            ("size(dyn(string(s + s)))", 2),
            ("size(bytes(bytes(s)))", 1),
        ] {
            assert_eq!(copies_of_s(src), copies, "{src}");
        }
    }

    #[test]
    fn allocation_budget_is_per_evaluation() {
        let mut ctx = allocating(1 << 10);
        ctx.add_variable_from_value("s", "a".repeat(400));
        for _ in 0..5 {
            assert_eq!(run(&ctx, "size(s + s)"), Ok(800.into()));
        }
        assert_eq!(
            run(&ctx, "size(s + s) + size(s + s)"),
            allocation_exceeded(1 << 10)
        );
    }

    #[test]
    fn allocation_budget_is_not_absorbed() {
        let mut ctx = allocating(1 << 10);
        ctx.add_variable_from_value("s", "a".repeat(1 << 10));
        for src in [
            "size(s + s) > 0 || true",
            "size(s + s) > 0 && false",
            "[1].all(x, size(s + s) < 0)",
            "[1].exists(x, size(s + s) < 0)",
            "[s + s][?0].hasValue()",
            "{'a': s + s}.?a.orValue('b')",
            "optional.of(s + s).orValue('b')",
        ] {
            assert_eq!(
                run_optional(&ctx, src),
                allocation_exceeded(1 << 10),
                "{src}"
            );
        }
    }

    #[test]
    fn allocation_budget_is_shared_with_reentrant_function_calls() {
        fn swallow(ftx: &FunctionContext) -> ResolveResult {
            let _ = Program::compile("s + s").unwrap().execute(ftx.ptx);
            Ok(Value::Bool(true))
        }
        let mut ctx = allocating(1 << 12);
        ctx.add_function("swallow", swallow).unwrap();
        // Copied to concatenate it, and again as the result: 4 times 400 each.
        ctx.add_variable_from_value("s", "a".repeat(400));
        assert_eq!(run(&ctx, "swallow() && swallow()"), Ok(true.into()));
        assert_eq!(
            run(&ctx, "swallow() && swallow() && swallow()"),
            allocation_exceeded(1 << 12)
        );
    }

    #[test]
    fn strings_that_borrow_their_bytes_are_copied_without_them() {
        let data = "a".repeat(1 << 20);
        let mut ctx = allocating(1 << 10);
        ctx.add_variable_as_val("s", Box::new(CelString::from(data.as_str())));
        assert_eq!(run(&ctx, "size([s, s].map(x, x))"), Ok(2.into()));
        // These make new ones out of them.
        assert_eq!(run(&ctx, "size(s + '')"), allocation_exceeded(1 << 10));
        assert_eq!(run(&ctx, "s"), allocation_exceeded(1 << 10));
    }

    #[test]
    fn what_a_call_returns_is_accounted_for_in_place_of_what_it_reserved() {
        const LIMIT: u64 = 1 << 10;
        let options = RuntimeOptions::default().with_max_allocated_bytes(LIMIT);
        let text = Ok(CowVal::owned(CelString::from("a".repeat(100))));
        let size = footprint::of_copy(text.as_ref().unwrap().as_ref());
        // More than it took, less, and for nothing.
        for (reserved, result, made) in [
            (LIMIT, &text, size),
            (1, &text, size),
            (LIMIT, &Err(ExecutionError::Interrupted), 0),
        ] {
            let frame = Frame::new(&options, None);
            let allocated = || frame.allocated_bytes.load(Ordering::Relaxed);
            let mut poller = Poller::new(Some(&frame));
            poller.reserve(reserved).unwrap();
            assert_eq!(allocated(), reserved);
            poller.settle(result).unwrap();
            assert_eq!(allocated(), made);
        }
    }

    #[test]
    fn budgets_are_enforced_side_by_side() {
        static INTERRUPTED: AtomicBool = AtomicBool::new(true);
        let mut env = Env::stdlib();
        env.set_options(
            RuntimeOptions::default()
                .with_max_iterations(3)
                .with_max_allocated_bytes(1 << 10),
        );
        let mut ctx = Context::with_env(Arc::new(env));
        ctx.add_variable_from_value("s", "a".repeat(1 << 10));
        assert_eq!(run(&ctx, "[1, 2, 3, 4].all(x, true)"), budget_exceeded(3));
        assert_eq!(run(&ctx, "size(s + s)"), allocation_exceeded(1 << 10));
        assert_eq!(run(&ctx, "[1, 2, 3].all(x, true)"), Ok(true.into()));
        ctx.set_interrupt(&INTERRUPTED);
        assert_eq!(run(&ctx, "size(s + s)"), Err(ExecutionError::Interrupted));
    }

    #[test]
    fn atomic_bool_interrupts_from_another_thread() {
        let flag = AtomicBool::new(false);
        let list: Vec<i64> = (0..1_000_000).collect();
        let mut ctx = Context::default();
        ctx.add_variable("list", list).unwrap();
        ctx.set_interrupt(&flag);
        // Each iteration runs another `all` over 1000 elements, so a full run takes seconds.
        let program = Program::compile("list.all(x, list.exists(y, y > x + 1000))").unwrap();
        let result = std::thread::scope(|scope| {
            let flag = &flag;
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                flag.store(true, Ordering::Relaxed);
            });
            program.execute(&ctx)
        });
        assert_eq!(result, Err(ExecutionError::Interrupted));
    }

    #[test]
    fn deadline_interrupts() {
        let deadline = Deadline::after(Duration::from_millis(10));
        let list: Vec<i64> = (0..1_000_000).collect();
        let mut ctx = Context::default();
        ctx.add_variable("list", list).unwrap();
        ctx.set_interrupt(&deadline);
        let program = Program::compile("list.all(x, list.exists(y, y > x + 1000))").unwrap();
        assert_eq!(program.execute(&ctx), Err(ExecutionError::Interrupted));
    }

    #[test]
    fn closure_interrupts() {
        let interrupt = || true;
        let mut ctx = Context::default();
        ctx.set_interrupt(&interrupt);
        assert_eq!(
            run(&ctx, "[1, 2].all(x, x > 0)"),
            Err(ExecutionError::Interrupted)
        );
    }

    #[test]
    fn nothing_is_evaluated_once_interrupted() {
        let interrupt = || true;
        let mut ctx = Context::default();
        ctx.set_interrupt(&interrupt);
        for src in ["1", "1 + 1", "true || false", "undeclared"] {
            assert_eq!(run(&ctx, src), Err(ExecutionError::Interrupted), "{src}");
        }
    }

    /// Evaluates `src`, where `trip(x)` is `x`, and trips the interrupt handle
    /// as it returns.
    fn run_tripping(src: &str) -> ResolveResult {
        tripping(|ctx| run_optional(ctx, src))
    }

    /// Runs `evaluate` in the context of [`run_tripping`].
    fn tripping(evaluate: impl FnOnce(&Context) -> ResolveResult) -> ResolveResult {
        let flag = Arc::new(AtomicBool::new(false));
        let tripped = flag.clone();
        let mut ctx = Context::default();
        ctx.add_function("trip", move |val: Value| {
            tripped.store(true, Ordering::Relaxed);
            val
        })
        .unwrap();
        ctx.add_variable("s", "s").unwrap();
        ctx.add_variable("l", vec![1, 2]).unwrap();
        ctx.add_variable("rows", vec!["s"]).unwrap();
        ctx.add_variable("m", HashMap::from([("k", "s")])).unwrap();
        ctx.set_interrupt(&*flag);
        evaluate(&ctx)
    }

    /// A call to the global function `name`, for those CEL has no syntax for.
    fn global_call(name: &str, args: Vec<Expression>) -> Expression {
        let call = Expr::Call(CallExpr {
            func_name: name.to_owned(),
            target: None,
            args,
        });
        Expression { id: 0, expr: call }
    }

    #[test]
    fn polls_once_the_operands_are_evaluated() {
        for src in [
            "size(trip(s))",
            "trip(s).size()",
            "trip(s) + s",
            "s + trip(s)",
            "trip(l) + l",
            "trip(s) == s",
            "s != trip(s)",
            "trip(s) < s",
            "trip(s) <= s",
            "s > trip(s)",
            "s >= trip(s)",
            "1 in trip(l)",
            "trip(1) in l",
            "[trip(s)]",
            "{1: trip(s)}",
            "trip(l) == 1",
            "trip(l) != 1",
            "trip(l) + 1",
            "trip(l) < 1",
            "trip(l) <= 1",
            "trip(l) > 1",
            "trip(l) >= 1",
            "1 == trip(l)",
            "1 != trip(l)",
            "1 < trip(l)",
            "1 <= trip(l)",
            "1 > trip(l)",
            "1 >= trip(l)",
            "1 + trip(l)",
            "{trip(s): 1}",
            "{'s': 1}[trip(s)]",
            "[1].map(x, trip(s))",
            // Copied out of what is indexed, for the optional to hold.
            "rows[?trip(0)]",
            "trip(1) == 1 ? m.?k : optional.none()",
        ] {
            assert_eq!(run_tripping(src), Err(ExecutionError::Interrupted), "{src}");
        }
    }

    /// An error may hold a copy of the operands, on either side.
    #[test]
    fn polls_before_going_on_past_an_error() {
        for src in [
            "1 - trip(l) == 1 || true",
            "trip(l) - 1 == 1 || true",
            "1 * trip(l) == 1 || true",
            "l[trip(1.5)] == 1 || true",
            "1 / trip(l) == 1 && false",
            "[1].exists(x, 1 % trip(l) == 1 || true)",
        ] {
            assert_eq!(run_tripping(src), Err(ExecutionError::Interrupted), "{src}");
        }
        // What `all` and `exists` wrap their predicates in, which has no syntax.
        let not_strictly_false = |src: &str| {
            let operand = Program::compile(src).unwrap().expression().clone();
            global_call(operators::NOT_STRICTLY_FALSE, vec![operand])
        };
        assert_eq!(
            tripping(|ctx| ctx.resolve(&not_strictly_false("1 - trip(l)"))),
            Err(ExecutionError::Interrupted)
        );
        assert_eq!(
            tripping(|ctx| ctx.resolve(&not_strictly_false("trip(1) == 2"))),
            Ok(false.into())
        );
        for (src, expected) in [
            ("trip(1) == 2 || true", true),
            ("trip(1) == 1 && false", false),
        ] {
            assert_eq!(run_tripping(src), Ok(expected.into()), "{src}");
        }
    }

    /// How many times the handle is polled by `evaluate`, with `l`, a list, and
    /// `i`, an int, to copy.
    fn polls_of(evaluate: impl Fn(&Context) -> ResolveResult) -> u64 {
        let mut env = Env::stdlib();
        env.add_extension(crate::extensions::bindings).unwrap();
        let env = Arc::new(env);
        let polls_until = |trips_on: u64| {
            let polls = AtomicU64::new(0);
            let interrupt = || polls.fetch_add(1, Ordering::Relaxed) + 1 >= trips_on;
            let mut ctx = Context::with_env(env.clone());
            ctx.add_variable("l", vec![1; 4096]).unwrap();
            ctx.add_variable("i", 1).unwrap();
            ctx.set_interrupt(&interrupt);
            let result = evaluate(&ctx);
            (result, polls.load(Ordering::Relaxed))
        };
        let (result, polls) = polls_until(u64::MAX);
        assert!(result.is_ok(), "{result:?}");
        for trips_on in 1..=polls {
            assert_eq!(
                polls_until(trips_on),
                (Err(ExecutionError::Interrupted), trips_on)
            );
        }
        polls
    }

    /// `src`, parsed with the macros of the bindings extension.
    fn parse_bindings(src: &str) -> Expression {
        let mut env = Env::stdlib();
        env.add_extension(crate::extensions::bindings).unwrap();
        env.compile(src).unwrap().expression().clone()
    }

    #[test]
    fn copying_what_a_binding_evaluates_to_is_polled_for() {
        // As evaluation starts, then ahead of each copy of `l`.
        let bound = parse_bindings("[cel.bind(x, 0, l)[0], cel.bind(x, 0, l)[0]]");
        assert_eq!(polls_of(|ctx| ctx.resolve(&bound)), 1 + 2);
        let bound = parse_bindings("[cel.bind(x, 0, i), cel.bind(x, 0, i)]");
        assert_eq!(polls_of(|ctx| ctx.resolve(&bound)), 1);
    }

    #[test]
    fn copying_the_slots_and_the_result_of_a_block_is_polled_for() {
        let block = |var: &str| {
            let slots = ["@index0", "@index1"].map(|slot| Expression {
                id: 0,
                expr: Expr::Ident(slot.to_owned()),
            });
            let [first, second] = slots;
            let slots = Expr::List(ListExpr {
                elements: vec![parse_bindings(var), first],
                optional_indices: vec![],
            });
            global_call(
                crate::extensions::bindings::BLOCK,
                vec![Expression { id: 0, expr: slots }, second],
            )
        };
        // As evaluation starts, for each of the slots, and for the result.
        let copies = block("l");
        assert_eq!(polls_of(|ctx| ctx.resolve(&copies)), 1 + 2 + 1);
        let copies = block("i");
        assert_eq!(polls_of(|ctx| ctx.resolve(&copies)), 1);
    }

    #[test]
    fn copying_what_an_accumulator_starts_as_is_polled_for_once() {
        let bound = parse_bindings("[cel.bind(x, l, x[0]), cel.bind(x, l, x[0])]");
        assert_eq!(polls_of(|ctx| ctx.resolve(&bound)), 1 + 2);
        let bound = parse_bindings("[cel.bind(x, i, x), cel.bind(x, i, x)]");
        assert_eq!(polls_of(|ctx| ctx.resolve(&bound)), 1);
    }

    #[test]
    fn resolve_all_polls_for_each_result() {
        let results = |var: &str| vec![parse_bindings(var); 4];
        let lists = results("l");
        assert_eq!(polls_of(|ctx| Value::resolve_all(&lists, ctx)), 1 + 4);
        let ints = results("i");
        assert_eq!(polls_of(|ctx| Value::resolve_all(&ints, ctx)), 1);
    }

    #[test]
    fn values_of_one_size_are_not_polled_for() {
        for (src, expected) in [
            ("trip(1) + 1", Value::Int(2)),
            ("trip(1) == 1", true.into()),
            ("trip(2.0) < 1.0", false.into()),
            ("[trip(1)]", vec![1].into()),
            ("{trip(1): 1}[1]", 1.into()),
            ("l[trip(1)]", 2.into()),
        ] {
            assert_eq!(run_tripping(src), Ok(expected), "{src}");
        }
        assert!(run_tripping("l[?trip(0)]").is_ok());
        // Not copied, but borrowed from what is indexed.
        assert_eq!(run_tripping("rows[trip(0)]"), Ok("s".into()));
    }

    /// Evaluates `src` with an interrupt handle that trips on poll `trips_on`,
    /// and returns how many times it was polled too. `list` and `others` are
    /// 300 ints each, none in both, `s` is a string of 32 KiB, and `nested` is
    /// that string in 40 maps, one within the other.
    fn run_polled(trips_on: u64, options: RuntimeOptions, src: &str) -> (ResolveResult, u64) {
        let mut env = Env::stdlib();
        env.add_extension(crate::extensions::lists).unwrap();
        env.add_extension(crate::extensions::sets).unwrap();
        env.add_extension(crate::extensions::strings).unwrap();
        env.set_options(options);
        let env = Arc::new(env);
        let program = env.compile(src).expect("must parse");
        let polls = AtomicU64::new(0);
        let interrupt = || polls.fetch_add(1, Ordering::Relaxed) + 1 >= trips_on;
        let mut ctx = Context::with_env(env);
        ctx.add_variable("list", (0..300).collect::<Vec<i64>>())
            .unwrap();
        ctx.add_variable("others", (300..600).collect::<Vec<i64>>())
            .unwrap();
        ctx.add_variable("s", "01".repeat(1 << 14)).unwrap();
        ctx.add_variable("zeros", "0".repeat(300)).unwrap();
        ctx.add_variable("digits", vec!["0"; 300]).unwrap();
        // Few, but each takes long to compare to the others.
        let texts: Vec<String> = (10..30)
            .map(|i| format!("{}{i}", "0".repeat(1 << 15)))
            .collect();
        ctx.add_variable("texts", texts).unwrap();
        ctx.add_variable("lists", (0..20).map(|i| vec![i]).collect::<Vec<_>>())
            .unwrap();
        let nested = (0..40).fold(Value::from("01".repeat(1 << 14)), |value, _| {
            Value::from(HashMap::from([("k", value)]))
        });
        ctx.add_variable_from_value("nested", nested);
        ctx.set_interrupt(&interrupt);
        let result = program.execute(&ctx);
        (result, polls.load(Ordering::Relaxed))
    }

    #[test]
    fn a_chain_of_operators_is_polled_at_every_link() {
        let (result, polls) = run_polled(4, RuntimeOptions::default(), "s + s + s + s + s");
        assert_eq!((result, polls), (Err(ExecutionError::Interrupted), 4));
        // As evaluation starts, then ahead of each of the four `+`.
        let (result, polls) = run_polled(u64::MAX, RuntimeOptions::default(), "s + s + s + s + s");
        assert!(result.is_ok());
        assert_eq!(polls, 5);
    }

    #[test]
    fn builtins_whose_work_outgrows_their_arguments_poll() {
        // More than any of these polls outside of the built-in it calls.
        const TRIPS_ON: u64 = 10;
        for (src, expected) in [
            ("list.distinct() == list", true),
            ("sets.contains(list, list)", true),
            ("sets.equivalent(list, list)", true),
            ("sets.intersects(list, others)", false),
            ("texts.distinct() == texts", true),
            ("sets.contains(texts, texts)", true),
            ("lists.distinct() == lists", true),
            ("sets.contains(lists, lists)", true),
            ("digits.join(s).size() == 300 + 299 * s.size()", true),
            ("zeros.replace('0', s).size() == 300 * s.size()", true),
            (
                "s.replace('0', s, 300).size() == s.size() * 301 - 300",
                true,
            ),
            ("'%s'.format([nested]).size() == s.size() + 40 * 5", true),
            (
                "'%x%x%x%x%x%x%x%x%x%x%x%x%x%x%x%x%x%x%x%x'.format(texts).size() \
                 == 20 * 2 * texts[0].size()",
                true,
            ),
            #[cfg(feature = "regex")]
            ("s.matches('(?:[01]{1,50}){1,50}[2-9]')", false),
            #[cfg(feature = "regex")]
            ("matches(s, '(?:[01]{1,50}){1,50}[2-9]')", false),
        ] {
            let (result, polls) = run_polled(u64::MAX, RuntimeOptions::default(), src);
            assert_eq!(result, Ok(expected.into()), "{src}");
            assert!(polls > TRIPS_ON, "{src}: only {polls} polls");
            let (result, polls) = run_polled(TRIPS_ON, RuntimeOptions::default(), src);
            assert_eq!(result, Err(ExecutionError::Interrupted), "{src}");
            assert_eq!(polls, TRIPS_ON, "{src}");
        }
    }

    #[test]
    fn the_work_of_builtins_is_not_charged_to_the_budget() {
        let options = RuntimeOptions::default().with_max_iterations(1);
        let (result, _) = run_polled(u64::MAX, options, "list.distinct().size()");
        assert_eq!(result, Ok(300.into()));
    }

    /// Which is what [`Poller::steps_to_compare`] counts on.
    #[test]
    fn a_value_of_one_size_is_compared_without_going_over_the_other() {
        #[derive(Debug)]
        struct Untouchable;

        impl Val for Untouchable {
            fn get_type(&self) -> &crate::common::types::Type {
                panic!("copying a value starts by asking for its type")
            }

            fn cel_type() -> &'static crate::common::types::Type {
                &crate::common::types::DYN_TYPE
            }

            fn equals(&self, _: &dyn Val) -> bool {
                panic!("not the one that is asked")
            }

            fn clone_as_boxed<'v>(&self) -> Box<dyn Val + 'v>
            where
                Self: 'v,
            {
                panic!("copied")
            }
        }

        let values: Vec<Box<dyn Val>> = vec![
            Box::new(CelBool::from(true)),
            Box::new(CelInt::from(1)),
            Box::new(CelUInt::from(1)),
            Box::new(CelDouble::from(1.0)),
            Box::new(CelNull),
            #[cfg(feature = "chrono")]
            Box::new(CelDuration::from(chrono::Duration::seconds(1))),
            #[cfg(feature = "chrono")]
            Box::new(CelTimestamp::from(
                chrono::DateTime::UNIX_EPOCH.fixed_offset(),
            )),
        ];
        let frame = Frame::new(&RuntimeOptions::default(), Some(&|| false));
        let poller = Poller::new(Some(&frame));
        for value in values {
            assert_eq!(poller.steps_to_compare(value.as_ref()), 1, "{value:?}");
            assert!(!value.equals(&Untouchable), "{value:?}");
        }
    }

    #[test]
    fn interrupt_set_on_a_child_scope_is_honoured() {
        let interrupt = || true;
        let root = Context::default();
        let mut child = root.new_inner_scope();
        child.set_interrupt(&interrupt);
        assert_eq!(
            run(&child, "[1, 2].all(x, x > 0)"),
            Err(ExecutionError::Interrupted)
        );
    }

    // In these, the first iteration trips the handle, for the second to observe.

    #[test]
    fn interrupt_is_not_absorbed_by_logical_or() {
        assert_eq!(
            run_tripping("[1, 2].all(x, x == 1 ? trip(true) : true) || true"),
            Err(ExecutionError::Interrupted)
        );
    }

    #[test]
    fn interrupt_stops_map_and_filter() {
        for src in [
            "[1, 2].map(x, x == 1 ? trip(x) : x)",
            "[1, 2].filter(x, x == 1 ? trip(true) : true)",
            "[1, 2].map(x, x == 1 ? trip(true) : true, x)",
        ] {
            assert_eq!(run_tripping(src), Err(ExecutionError::Interrupted), "{src}");
        }
    }

    #[test]
    fn interrupt_check_frequency_gates_polling() {
        let polls = AtomicU64::new(0);
        let interrupt = || {
            polls.fetch_add(1, Ordering::Relaxed);
            false
        };
        let mut env = Env::stdlib();
        env.set_options(RuntimeOptions::default().with_interrupt_check_frequency(10));
        let mut ctx = Context::with_env(Arc::new(env));
        ctx.set_interrupt(&interrupt);
        let list: Vec<i64> = (0..100).collect();
        ctx.add_variable("list", list).unwrap();
        // Once as evaluation starts, then every 10 of the 100 iterations.
        assert_eq!(run(&ctx, "list.all(x, x >= 0)"), Ok(true.into()));
        assert_eq!(polls.swap(0, Ordering::Relaxed), 1 + 10);
        // The 100 calls count as the 100 iterations do.
        assert_eq!(run(&ctx, "list.all(x, int(x) >= 0)"), Ok(true.into()));
        assert_eq!(polls.load(Ordering::Relaxed), 1 + 20);
    }

    #[test]
    fn function_observing_interrupt_is_sticky() {
        // The handle is only tripped while the function runs: nothing but its
        // having observed that can fail the evaluation.
        let flag = Arc::new(AtomicBool::new(false));
        let tripped = flag.clone();
        let mut ctx = Context::default();
        ctx.add_function("observe", move |ftx: &FunctionContext| -> ResolveResult {
            assert!(!ftx.is_interrupted());
            tripped.store(true, Ordering::Relaxed);
            assert!(ftx.is_interrupted());
            tripped.store(false, Ordering::Relaxed);
            Ok(Value::Bool(false))
        })
        .unwrap();
        ctx.set_interrupt(&*flag);
        assert_eq!(run(&ctx, "observe()"), Err(ExecutionError::Interrupted));
    }

    #[test]
    fn fatal_function_error_is_not_absorbed_by_all_or_exists() {
        // Neither function polls the frame, so it never records the abort:
        // only the error carries it.
        fn interrupted(_: &FunctionContext) -> ResolveResult {
            Err(ExecutionError::Interrupted)
        }
        fn over_budget(_: &FunctionContext) -> ResolveResult {
            Err(ExecutionError::IterationBudgetExceeded { limit: 1 })
        }
        let mut ctx = Context::default();
        ctx.add_function("interrupted", interrupted).unwrap();
        ctx.add_function("overBudget", over_budget).unwrap();
        // The second element settles the result, which would absorb an
        // ordinary error from the first.
        assert_eq!(
            run(&ctx, "[0, 1].all(x, x == 0 ? interrupted() : false)"),
            Err(ExecutionError::Interrupted)
        );
        assert_eq!(
            run(&ctx, "[0, 1].exists(x, x == 0 ? interrupted() : true)"),
            Err(ExecutionError::Interrupted)
        );
        assert_eq!(
            run(&ctx, "[0, 1].all(x, x == 0 ? overBudget() : false)"),
            budget_exceeded(1)
        );
    }

    #[test]
    fn function_without_interrupt_is_not_interrupted() {
        fn observe(ftx: &FunctionContext) -> ResolveResult {
            Ok(Value::Bool(ftx.is_interrupted()))
        }
        let mut ctx = Context::default();
        ctx.add_function("observe", observe).unwrap();
        assert_eq!(run(&ctx, "observe()"), Ok(false.into()));
    }

    #[test]
    fn interrupt_wins_over_budget() {
        let flag = AtomicBool::new(false);
        let options = RuntimeOptions::default().with_max_iterations(1);
        let frame = Frame::new(&options, Some(&flag));
        assert!(frame.tick().is_ok());
        assert_eq!(
            frame.tick(),
            Err(ExecutionError::IterationBudgetExceeded { limit: 1 })
        );
        flag.store(true, Ordering::Relaxed);
        assert!(frame.observe_interrupt());
        assert_eq!(frame.finish(Ok(())), Err(ExecutionError::Interrupted));
    }

    #[test]
    fn a_poller_polls_each_time_it_has_counted_enough_steps() {
        let polls = AtomicU64::new(0);
        let interrupt = || {
            polls.fetch_add(1, Ordering::Relaxed);
            false
        };
        let frame = Frame::new(&RuntimeOptions::default(), Some(&interrupt));
        let mut poller = Poller::new(Some(&frame));
        let mut polls_after = |steps| {
            poller.advance(steps).unwrap();
            polls.load(Ordering::Relaxed)
        };
        for polled in 0..3 {
            for _ in 1..Poller::STEPS_PER_POLL {
                assert_eq!(polls_after(1), polled);
            }
            assert_eq!(polls_after(1), polled + 1);
        }
        // It starts over, however many steps it was told of at once.
        assert_eq!(polls_after(usize::MAX), 4);
        assert_eq!(polls_after(Poller::STEPS_PER_POLL - 1), 4);
        assert_eq!(polls_after(1), 5);
    }

    #[test]
    fn advancing_bytes_polls_in_proportion_to_length() {
        let polls = AtomicU64::new(0);
        let interrupt = || {
            polls.fetch_add(1, Ordering::Relaxed);
            false
        };
        let frame = Frame::new(&RuntimeOptions::default(), Some(&interrupt));
        let mut poller = Poller::new(Some(&frame));
        poller
            .advance_bytes(Poller::BYTES_PER_STEP * (Poller::STEPS_PER_POLL - 2))
            .unwrap();
        assert_eq!(polls.load(Ordering::Relaxed), 0);
        poller.advance_bytes(0).unwrap();
        assert_eq!(polls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn any_equal_polls_and_stops_on_interrupt() {
        let polls = AtomicU64::new(0);
        let interrupt = || polls.fetch_add(1, Ordering::Relaxed) + 1 >= 2;
        let frame = Frame::new(&RuntimeOptions::default(), Some(&interrupt));
        let mut poller = Poller::new(Some(&frame));
        let target = CelList::from(vec![]);
        let items: Vec<CelInt> = (0..5).map(CelInt::from).collect();
        assert_eq!(
            poller.any_equal(items.iter().map(|i| i as &dyn Val), &target),
            Err(ExecutionError::Interrupted)
        );
        assert_eq!(polls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn comparing_takes_as_many_steps_as_the_value_is_large() {
        let frame = Frame::new(&RuntimeOptions::default(), Some(&|| false));
        let poller = Poller::new(Some(&frame));
        let steps = |len: usize| {
            let string = CelString::from("a".repeat(len));
            let bytes = CelBytes::from(vec![0; len]);
            let steps = poller.steps_to_compare(&string);
            assert_eq!(steps, poller.steps_to_compare(&bytes));
            steps
        };
        assert_eq!(poller.steps_to_compare(&CelInt::from(1)), 1);
        assert_eq!(steps(0), 1);
        assert_eq!(steps(Poller::BYTES_PER_STEP - 1), 1);
        assert_eq!(steps(Poller::BYTES_PER_STEP), 2);
        assert_eq!(steps(100 * Poller::BYTES_PER_STEP), 101);
        assert_eq!(
            poller.steps_to_compare(&CelList::from(vec![])),
            Poller::STEPS_PER_POLL
        );
    }

    #[test]
    fn a_poller_without_a_handle_counts_no_steps() {
        let options = RuntimeOptions::default().with_max_iterations(1);
        let budget_only = Frame::new(&options, None);
        for frame in [None, Some(&budget_only)] {
            let poller = Poller::new(frame);
            assert!(!poller.has_interrupt());
            let string = CelString::from("a".repeat(100 * Poller::BYTES_PER_STEP));
            assert_eq!(poller.steps_to_compare(&string), 0);
        }
    }

    #[test]
    fn frame_records_first_budget_only() {
        let options = RuntimeOptions::default().with_max_iterations(1);
        let frame = Frame::new(&options, None);
        assert!(frame.tick().is_ok());
        assert_eq!(
            frame.tick(),
            Err(ExecutionError::IterationBudgetExceeded { limit: 1 })
        );
        // Sticky: still failing, and finish() overrides a value.
        assert_eq!(
            frame.tick(),
            Err(ExecutionError::IterationBudgetExceeded { limit: 1 })
        );
        assert_eq!(
            frame.finish(Ok(())),
            Err(ExecutionError::IterationBudgetExceeded { limit: 1 })
        );
    }

    #[test]
    fn limits_skips_fixed_size_and_owned_moves() {
        let polls = AtomicU64::new(0);
        let interrupt = || {
            polls.fetch_add(1, Ordering::Relaxed);
            false
        };
        let frame = Frame::new(&RuntimeOptions::default(), Some(&interrupt));
        let limits = Limits::new(Some(&frame));
        let take_polls = || polls.swap(0, Ordering::Relaxed);

        let int = CelInt::from(1);
        let text = CelString::from("hello");
        let borrowed_int = CowVal::Borrowed(&int as &dyn Val);
        let borrowed_text = CowVal::Borrowed(&text as &dyn Val);

        limits.poll_val(&borrowed_int).unwrap();
        limits.poll_pair(&borrowed_int, &borrowed_int).unwrap();
        assert_eq!(take_polls(), 0);

        limits.poll_val(&borrowed_text).unwrap();
        assert_eq!(take_polls(), 1);
        limits.poll_pair(&borrowed_int, &borrowed_text).unwrap();
        assert_eq!(take_polls(), 1);
        limits.poll_pair(&borrowed_text, &borrowed_int).unwrap();
        assert_eq!(take_polls(), 1);

        // Moving an owned variable-size value doesn't poll; copying a borrowed one does.
        let _ = limits.own(CowVal::owned(CelString::from("owned"))).unwrap();
        assert_eq!(take_polls(), 0);
        let _ = limits.own(borrowed_int).unwrap();
        assert_eq!(take_polls(), 0);
        let _ = limits.own(borrowed_text).unwrap();
        assert_eq!(take_polls(), 1);

        limits.poll_after_error::<()>(&Ok(())).unwrap();
        assert_eq!(take_polls(), 0);
        limits
            .poll_after_error::<()>(&Err(ExecutionError::DivisionByZero(Value::Int(1))))
            .unwrap();
        assert_eq!(take_polls(), 1);
    }

    #[test]
    fn context_stays_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Context>();
    }
}
