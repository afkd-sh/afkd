//! What a command prints on stdout, the binary's own lines and these clients' alike, written so
//! a write that fails never panics, as `println!` does. After the first failed write nothing more
//! is written. A reader that went away, as `head` does in `afkd runs | head`, ends the output
//! and says nothing; any other fault, such as a full disk, is named once on stderr, and
//! [`failed`] then fails the command. The command runs on to its end either way, so one that
//! acts between its lines, `afkd self-uninstall --yes` removing item after item or `afkd
//! --install FILE` arming the services it reloaded, is never left half done.
//!
//! A daemon run prints no answer: the lines it prints before its log starts go through
//! [`record`], under its log's rule, so a write that fails is dropped and never fails the run.

use std::fmt::{Arguments, Display};
use std::io::{self, ErrorKind, Write};
use std::sync::atomic::{AtomicU8, Ordering};

/// Stdout is written.
const OPEN: u8 = 0;
/// Its reader went away: nothing more is written, and the command's outcome stands.
const CLOSED: u8 = 1;
/// Another write fault, named on stderr: nothing more is written, and the command fails.
const FAILED: u8 = 2;

/// The process's stdout, which every line goes through.
static STDOUT: Sink = Sink::new();

/// Prints `text` and a newline on stdout.
pub fn line(text: impl Display) {
    STDOUT.write(io::stdout().lock(), io::stderr(), format_args!("{text}\n"));
}

/// Prints `text` on stdout as it is, with no newline added.
pub fn text(text: impl Display) {
    STDOUT.write(io::stdout().lock(), io::stderr(), format_args!("{text}"));
}

/// Prints `text` and a newline on stdout as a running daemon logs a record: a write that fails
/// is dropped, says nothing and never makes [`failed`] true, whatever its fault.
pub fn record(text: impl Display) {
    record_to(io::stdout().lock(), format_args!("{text}\n"));
}

/// Writes to stdout through `write`, which holds a writer of its own, such as a coloured
/// one, and flushes it. Runs nothing once a write has failed, and a fault it returns is handled
/// as a [`line()`]'s fault is.
pub fn write_with(write: impl FnOnce() -> io::Result<()>) {
    STDOUT.write_with(io::stderr(), write);
}

/// Returns whether a write to stdout failed for a reason other than a reader that went away,
/// which fails a command that would otherwise succeed.
#[must_use]
pub fn failed() -> bool {
    STDOUT.failed()
}

/// Writes `args` to `out` and flushes it, dropping any fault.
fn record_to(mut out: impl Write, args: Arguments<'_>) {
    let _ = out.write_fmt(args).and_then(|()| out.flush());
}

/// One stream's state: [`OPEN`], [`CLOSED`] or [`FAILED`]. The first fault decides it.
#[derive(Debug)]
struct Sink {
    state: AtomicU8,
}

impl Sink {
    const fn new() -> Self {
        Self {
            state: AtomicU8::new(OPEN),
        }
    }

    /// Writes `args` to `out` and flushes it, so a fault shows at this write and not when the
    /// process exits, as [`Self::write_with`] runs a write.
    fn write(&self, mut out: impl Write, err: impl Write, args: Arguments<'_>) {
        self.write_with(err, || out.write_fmt(args).and_then(|()| out.flush()));
    }

    /// Runs `write` unless a write has failed, and takes the fault it returns: a reader that
    /// went away closes the stream, and any other fault is named on `err` and fails it.
    fn write_with(&self, mut err: impl Write, write: impl FnOnce() -> io::Result<()>) {
        if self.state.load(Ordering::Acquire) != OPEN {
            return;
        }
        let Err(fault) = write() else {
            return;
        };
        let state = if fault.kind() == ErrorKind::BrokenPipe {
            CLOSED
        } else {
            FAILED
        };
        if self
            .state
            .compare_exchange(OPEN, state, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            && state == FAILED
        {
            let _ = writeln!(err, "afkd: cannot write to stdout: {fault}");
        }
    }

    fn failed(&self) -> bool {
        self.state.load(Ordering::Acquire) == FAILED
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A writer that fails every write with `kind`, counting the writes it was handed.
    struct Failing<'a> {
        kind: ErrorKind,
        writes: &'a mut usize,
    }

    impl Write for Failing<'_> {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            *self.writes += 1;
            Err(io::Error::from(self.kind))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_line_is_written_whole() {
        let sink = Sink::new();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        sink.write(&mut out, &mut err, format_args!("{}\n", "日本 ✓ 🚀"));
        sink.write(&mut out, &mut err, format_args!("{}", "no newline"));
        assert_eq!(String::from_utf8(out).unwrap(), "日本 ✓ 🚀\nno newline");
        assert_eq!(String::from_utf8_lossy(&err), "");
        assert!(!sink.failed());
    }

    #[test]
    fn a_record_is_written_whole_and_its_fault_dropped() {
        let mut out = Vec::new();
        record_to(&mut out, format_args!("{}\n", "日本 ✓ 🚀"));
        assert_eq!(String::from_utf8(out).unwrap(), "日本 ✓ 🚀\n");

        let mut writes = 0;
        let out = Failing {
            kind: ErrorKind::StorageFull,
            writes: &mut writes,
        };
        record_to(out, format_args!("line\n"));
        assert_eq!(writes, 1, "a record is tried once and its fault dropped");
    }

    #[test]
    fn a_reader_that_went_away_ends_the_output_quietly() {
        let sink = Sink::new();
        let (mut writes, mut err) = (0, Vec::new());
        for _ in 0..3 {
            let out = Failing {
                kind: ErrorKind::BrokenPipe,
                writes: &mut writes,
            };
            sink.write(out, &mut err, format_args!("line\n"));
        }
        assert_eq!(writes, 1, "nothing is written after the reader went away");
        assert_eq!(String::from_utf8_lossy(&err), "");
        assert!(!sink.failed(), "a reader that went away fails nothing");
    }

    #[test]
    fn a_write_of_its_own_faults_as_a_line_does() {
        let sink = Sink::new();
        let (mut runs, mut err) = (0, Vec::new());
        for kind in [ErrorKind::BrokenPipe, ErrorKind::StorageFull] {
            sink.write_with(&mut err, || {
                runs += 1;
                Err(io::Error::from(kind))
            });
        }
        assert_eq!(runs, 1, "no write runs after the reader went away");
        assert_eq!(String::from_utf8_lossy(&err), "");
        assert!(!sink.failed());

        let sink = Sink::new();
        sink.write_with(&mut err, || Err(io::Error::from(ErrorKind::StorageFull)));
        assert_eq!(
            String::from_utf8_lossy(&err),
            "afkd: cannot write to stdout: no storage space\n"
        );
        assert!(sink.failed());
    }

    #[test]
    fn another_fault_is_named_once_and_fails_the_command() {
        let sink = Sink::new();
        let (mut writes, mut err) = (0, Vec::new());
        for _ in 0..3 {
            let out = Failing {
                kind: ErrorKind::StorageFull,
                writes: &mut writes,
            };
            sink.write(out, &mut err, format_args!("line\n"));
        }
        assert_eq!(writes, 1, "nothing is written after the fault");
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "afkd: cannot write to stdout: no storage space\n"
        );
        assert!(sink.failed());
    }
}
