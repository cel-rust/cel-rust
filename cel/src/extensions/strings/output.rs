//! Bounded, interruptible string assembly shared by the strings extension's
//! growing built-ins (`join`, `replace`, `format`).

use crate::runtime::Poller;
use crate::ExecutionError;
use std::fmt::{self, Write as _};

/// The result of a built-in that may outgrow its arguments, put together piece
/// by piece.
///
/// It polls the interrupt handle on the way, and fails as soon as the allocation
/// budget has no room for what is put together so far. Running out of memory for
/// the buffer is a [`ExecutionError::FunctionError`] rather than aborting the
/// process. That's only so for the buffer itself: what a built-in allocates to
/// work out the parts, and the copy that makes a [`Value`](crate::Value) of
/// its result, still abort.
pub(super) struct Output<'p, 'f> {
    poller: &'p mut Poller<'f>,
    /// The name of the built-in, for errors to tell.
    function: &'static str,
    text: String,
    /// The bytes that the allocation budget, if any, has been charged for. It's
    /// charged for what the buffer has to hold each time it grows, not for each
    /// part, as most are small and there are many: until
    /// [`into_string`](Self::into_string), what's put together can be as much
    /// longer as the buffer had to spare.
    reserved: usize,
}

impl<'p, 'f> Output<'p, 'f> {
    /// An empty output, with room for `len` bytes.
    pub(super) fn with_capacity(
        poller: &'p mut Poller<'f>,
        function: &'static str,
        len: usize,
    ) -> Result<Self, ExecutionError> {
        let mut output = Self {
            poller,
            function,
            text: String::new(),
            reserved: 0,
        };
        output.try_reserve(len)?;
        Ok(output)
    }

    /// Ensures there is room for at least `additional` more bytes, polling if
    /// growing would copy the existing buffer.
    pub(super) fn reserve(&mut self, additional: usize) -> Result<(), ExecutionError> {
        if additional > self.text.capacity() - self.text.len() {
            self.grow(additional)?;
        }
        Ok(())
    }

    /// Appends `part`, polling for both any buffer growth and the copy itself.
    #[inline]
    pub(super) fn push(&mut self, part: &str) -> Result<(), ExecutionError> {
        if part.len() > self.text.capacity() - self.text.len() {
            self.grow(part.len())?;
        }
        self.poller.advance_bytes(part.len())?;
        self.text.push_str(part);
        Ok(())
    }

    /// Appends formatted output directly into the buffer without an
    /// intermediate heap `String`.
    pub(super) fn write_fmt(&mut self, args: fmt::Arguments<'_>) -> Result<(), ExecutionError> {
        struct Adapter<'a, 'p, 'f> {
            out: &'a mut Output<'p, 'f>,
            error: Option<ExecutionError>,
        }

        impl fmt::Write for Adapter<'_, '_, '_> {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                match self.out.push(s) {
                    Ok(()) => Ok(()),
                    Err(err) => {
                        self.error = Some(err);
                        Err(fmt::Error)
                    }
                }
            }
        }

        let mut adapter = Adapter {
            out: self,
            error: None,
        };
        match adapter.write_fmt(args) {
            Ok(()) => Ok(()),
            Err(_) => Err(adapter
                .error
                .expect("Output::write_fmt only fails when push fails")),
        }
    }

    /// An empty output of the same built-in, to put a part together that isn't
    /// next.
    pub(super) fn scratch(&mut self) -> Output<'_, 'f> {
        Output {
            poller: self.poller,
            function: self.function,
            text: String::new(),
            reserved: 0,
        }
    }

    /// Finishes assembly and returns the built string, which is accounted for by
    /// its length: much more room than that isn't for it to keep.
    pub(super) fn into_string(mut self) -> Result<String, ExecutionError> {
        if self.poller.has_allocation_budget() {
            self.budget_for(0)?;
            if self.text.capacity() / 2 > self.text.len() {
                self.text.shrink_to_fit();
            }
        }
        Ok(self.text)
    }

    /// Charges the allocation budget for `additional` more bytes than there are.
    fn budget_for(&mut self, additional: usize) -> Result<(), ExecutionError> {
        let len = self.text.len().saturating_add(additional);
        if len > self.reserved {
            self.poller.reserve((len - self.reserved) as u64)?;
            self.reserved = len;
        }
        Ok(())
    }

    /// Makes room for `additional` bytes, which may take copying all there is.
    #[cold]
    fn grow(&mut self, additional: usize) -> Result<(), ExecutionError> {
        self.poller.advance_bytes(self.text.len())?;
        self.try_reserve(additional)
    }

    fn try_reserve(&mut self, additional: usize) -> Result<(), ExecutionError> {
        self.budget_for(additional)?;
        self.text.try_reserve(additional).map_err(|_| {
            ExecutionError::function_error(
                self.function,
                format!(
                    "not enough memory for a result of at least {} bytes",
                    self.text.len().saturating_add(additional)
                ),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Output;
    use crate::runtime::{Frame, Poller, RuntimeOptions};
    use crate::ExecutionError;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn a_result_too_large_for_memory_is_an_error() {
        let mut poller = Poller::new(None);
        let output = Output::with_capacity(&mut poller, "join", usize::MAX);
        assert_eq!(
            output.err(),
            Some(ExecutionError::function_error(
                "join",
                format!(
                    "not enough memory for a result of at least {} bytes",
                    usize::MAX
                )
            ))
        );
    }

    #[test]
    fn making_room_for_a_result_counts_as_copying_it() {
        let polls = AtomicU64::new(0);
        let interrupt = || {
            polls.fetch_add(1, Ordering::Relaxed);
            false
        };
        let frame = Frame::new(&RuntimeOptions::default(), Some(&interrupt));
        let mut poller = Poller::new(Some(&frame));
        let mut output = Output::with_capacity(&mut poller, "replace", 1 << 20).unwrap();
        let mut polls_after = |part: &str| {
            output.push(part).unwrap();
            polls.swap(0, Ordering::Relaxed)
        };
        let full = "a".repeat(1 << 20);
        assert_eq!(polls_after(&full), 1);
        // There is no room left: this takes copying `full`.
        assert_eq!(polls_after("b"), 1);
        assert_eq!(polls_after("c"), 0);
    }

    #[test]
    fn what_fits_in_the_buffer_is_accounted_for_in_the_end() {
        let assemble = |limit: u64| {
            let options = RuntimeOptions::default().with_max_allocated_bytes(limit);
            let frame = Frame::new(&options, None);
            let mut poller = Poller::new(Some(&frame));
            let mut output = Output::with_capacity(&mut poller, "format", 100)?;
            output.push(&"a".repeat(100))?;
            // Grows to more than it takes, which the next part fits in.
            output.push("a")?;
            assert!(output.text.capacity() >= 150);
            output.push(&"a".repeat(49))?;
            assert_eq!(output.reserved, 101);
            output.into_string()
        };
        assert_eq!(assemble(150), Ok("a".repeat(150)));
        for limit in [149, 101, 100, 99] {
            let exceeded = ExecutionError::AllocationBudgetExceeded { limit };
            assert_eq!(assemble(limit), Err(exceeded));
        }
    }

    #[test]
    fn write_fmt_streams_and_propagates_interrupts() {
        let mut poller = Poller::new(None);
        let mut out = Output::with_capacity(&mut poller, "format", 0).unwrap();
        out.write_fmt(format_args!("{}-{:X}", -42, 255u64)).unwrap();
        assert_eq!(out.into_string().unwrap(), "-42-FF");

        let interrupt = || true;
        let frame = Frame::new(&RuntimeOptions::default(), Some(&interrupt));
        let mut poller = Poller::new(Some(&frame));
        let mut out = Output::with_capacity(&mut poller, "format", 0).unwrap();
        let large = "x".repeat(1 << 20);
        assert_eq!(
            out.write_fmt(format_args!("{large}")),
            Err(ExecutionError::Interrupted)
        );
    }
}
