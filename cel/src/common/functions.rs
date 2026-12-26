//! The signature of a function overload.
use crate::common::traits::TraitSet;
use crate::common::value::{CowVal, FromVal, Val};
use crate::runtime::{Limits, Poller};
use crate::ExecutionError;

/// Not used: overloads are declared with
/// [`Env::add_overload`](crate::Env::add_overload), and operators dispatch
/// through the traits of [`traits`](crate::common::traits).
#[allow(dead_code)]
pub struct Overload {
    operator: String,
    operand_trait: TraitSet,
    op: Function,
}

/// A function overload. It receives its arguments as [`CowVal`]s bounded by
/// the caller's `'b` borrow and `'v` value lifetime, and may hand one of
/// them back unchanged.
///
/// A member overload, `x.f(y)`, receives its target `x` as its first
/// argument. The arguments are of the types the overload was declared for,
/// see [`Env::add_overload`](crate::Env::add_overload); the
/// [`add_overload!`](crate::add_overload) macros write the downcasts for a
/// plain Rust `fn`.
///
/// A `fn` captures nothing: an overload that needs to, say the settings of
/// the library declaring it, is a closure, added with
/// [`Env::add_overload_with`](crate::Env::add_overload_with).
pub type Function = for<'b, 'v> fn(Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError>;

/// A closure implementing an overload, as a [`Function`] does.
pub(crate) type Closure = dyn for<'b, 'v> Fn(Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError>
    + Send
    + Sync
    + std::panic::UnwindSafe
    + std::panic::RefUnwindSafe;

/// A [`Closure`] whose result can outgrow its arguments: it checks the allocation
/// budget ahead of making it.
pub(crate) type LimitedClosure = dyn for<'b, 'v> Fn(&mut Poller<'_>, Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError>
    + Send
    + Sync
    + std::panic::UnwindSafe
    + std::panic::RefUnwindSafe;

/// A built-in implementing an overload, whose work outgrows its arguments: it
/// polls the interrupt handle as it goes. Made with [`interruptible!`].
#[derive(Clone, Copy)]
pub(crate) struct Interruptible {
    /// The built-in, told what to poll.
    pub(crate) polled: for<'b, 'v> fn(
        &mut Poller<'_>,
        Vec<CowVal<'b, 'v>>,
    ) -> Result<CowVal<'b, 'v>, ExecutionError>,
    /// The same built-in, with nothing to poll: for those who look the overload
    /// up, as a [`Function`] has no way to be told.
    pub(crate) plain: Function,
}

/// The [`Interruptible`] of a built-in, given the path of a `fn` that takes a
/// [`Poller`] ahead of its arguments.
macro_rules! interruptible {
    ($builtin:path) => {
        $crate::common::functions::Interruptible {
            polled: $builtin,
            plain: |args| $builtin(&mut $crate::runtime::Poller::new(None), args),
        }
    };
}
pub(crate) use interruptible;

/// `args` as the `N` arguments of an overload that takes them as they come,
/// rather than through the [`add_overload!`](crate::add_overload) macros.
pub(crate) fn take_args<'b, 'v, const N: usize>(
    args: Vec<CowVal<'b, 'v>>,
) -> Result<[CowVal<'b, 'v>; N], ExecutionError> {
    args.try_into()
        .map_err(|args: Vec<_>| ExecutionError::invalid_argument_count(N, args.len()))
}

/// `val` downcast to the `T` its overload was registered with.
pub(crate) fn arg<'b, 'v, T: FromVal<'b, 'v> + Val>(
    val: &'b (dyn Val + 'v),
) -> Result<&'b T, ExecutionError> {
    val.downcast_ref::<T>()
        .ok_or_else(|| ExecutionError::UnexpectedType {
            got: val.get_type().name().to_owned(),
            want: T::cel_type().name().to_owned(),
        })
}

/// The implementation of an overload: a [`Function`], a closure, which holds
/// what it captured, an [`Interruptible`] built-in, or one that only
/// forwards what it's given.
pub(crate) enum Op {
    Function(Function),
    Closure(Box<Closure>),
    LimitedClosure(Box<LimitedClosure>),
    Interruptible(Interruptible),
    /// Hands back one of its arguments, or what one holds, as it got it: borrowed if
    /// it was, and with nothing new to account for.
    Forwarding(Function),
}

impl Op {
    /// Calls the overload with `args`, under the active evaluation `limits`, which
    /// account for its result.
    #[inline]
    pub(crate) fn call<'b, 'v>(
        &self,
        limits: Limits<'_>,
        args: Vec<CowVal<'b, 'v>>,
    ) -> Result<CowVal<'b, 'v>, ExecutionError> {
        if limits.has_allocation_budget() && !matches!(self, Op::Forwarding(_)) {
            let mut poller = limits.poller();
            let result = self.call_unaccounted(&mut poller, args);
            poller.settle(&result)?;
            return result;
        }
        self.call_unaccounted(&mut limits.poller(), args)
    }

    #[inline(always)]
    fn call_unaccounted<'b, 'v>(
        &self,
        poller: &mut Poller<'_>,
        args: Vec<CowVal<'b, 'v>>,
    ) -> Result<CowVal<'b, 'v>, ExecutionError> {
        match self {
            Op::Function(op) => op(args),
            Op::Closure(op) => op(args),
            Op::LimitedClosure(op) => op(poller, args),
            Op::Interruptible(op) => (op.polled)(poller, args),
            Op::Forwarding(op) => op(args),
        }
    }

    /// The overload as a [`Function`], which nothing interrupts: `None` for a
    /// closure.
    pub(crate) fn as_function(&self) -> Option<Function> {
        match self {
            Op::Function(op) | Op::Forwarding(op) => Some(*op),
            Op::Interruptible(op) => Some(op.plain),
            Op::Closure(_) | Op::LimitedClosure(_) => None,
        }
    }
}
