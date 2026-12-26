//! Bounded, interruptible string assembly shared by the strings extension's
//! growing built-ins (`join`, `replace`, `format`).

use crate::runtime::Poller;
use crate::ExecutionError;
use std::fmt::{self, Write as _};

/// The result of a built-in that may outgrow its arguments, put together piece
/// by piece.
///
/// It polls the interrupt handle on the way, and running out of memory for
/// the buffer is a [`ExecutionError::FunctionError`] rather than aborting the
/// process. That's only so for the buffer itself: what a built-in allocates to
/// work out the parts, and the copy that makes a [`Value`](crate::Value) of
/// its result, still abort.
pub(super) struct Output<'p, 'f> {
    poller: &'p mut Poller<'f>,
    /// The name of the built-in, for errors to tell.
    function: &'static str,
    text: String,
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
        }
    }

    /// Finishes assembly and returns the built string.
    pub(super) fn into_string(self) -> String {
        self.text
    }

    /// Makes room for `additional` bytes, which may take copying all there is.
    #[cold]
    fn grow(&mut self, additional: usize) -> Result<(), ExecutionError> {
        self.poller.advance_bytes(self.text.len())?;
        self.try_reserve(additional)
    }

    fn try_reserve(&mut self, additional: usize) -> Result<(), ExecutionError> {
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
    fn write_fmt_streams_and_propagates_interrupts() {
        let mut poller = Poller::new(None);
        let mut out = Output::with_capacity(&mut poller, "format", 0).unwrap();
        out.write_fmt(format_args!("{}-{:X}", -42, 255u64)).unwrap();
        assert_eq!(out.into_string(), "-42-FF");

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
