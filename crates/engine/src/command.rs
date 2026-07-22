//! The command seam: running a shell command line in a run's context.
//!
//! The trait here is a boundary the pure engine calls but never satisfies
//! itself: real process work lives in the effectful adapter crate. Keeping the
//! definition here (and the implementation there) makes the dependency arrow
//! physically prevent effectful code from leaking into the interpreter.

use std::time::Duration;

use crate::context::RunContext;
use crate::trace::OutSize;

/// The result of running a shell command through a [`CommandRunner`].
///
/// A plain value (rather than [`std::process::ExitStatus`]) so the interpreter's
/// command and conditional branches are testable with no real process: a fake
/// runner constructs the status it wants the step to observe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandStatus {
    /// The exit code, or `None` when the process was terminated by a signal
    /// with no status.
    code: Option<i32>,
}

impl CommandStatus {
    /// A clean exit (code 0).
    pub fn ok() -> Self {
        Self { code: Some(0) }
    }

    /// An exit carrying `code`.
    pub fn code(code: i32) -> Self {
        Self { code: Some(code) }
    }

    /// Termination by a signal, with no exit status.
    pub fn signalled() -> Self {
        Self { code: None }
    }

    /// Whether the command succeeded (exit code 0).
    pub fn succeeded(&self) -> bool {
        self.code == Some(0)
    }

    /// Whether the process was terminated by a signal (no exit code). Lets the
    /// interpreter close a signalled `run_cmd` node as
    /// [`NodeStatus::Killed`](crate::trace::NodeStatus::Killed) rather than a plain
    /// `Failed`, without exposing the private `code` — a purely additive read that
    /// leaves [`succeeded`](CommandStatus::succeeded) (and so `Guard::Cmd`
    /// truthiness) untouched.
    pub(crate) fn was_signalled(&self) -> bool {
        self.code.is_none()
    }
}

/// The full result of an **awaited** `run_cmd`: the terminal [`CommandStatus`], the
/// engine-adapter-measured wall span, and the stdout+stderr line count of its output.
/// Nests [`CommandStatus`] unchanged, so `ok()`/`code()`/`succeeded()` keep working
/// and `Guard::Cmd` truthiness is untouched.
///
/// A detached spawn produces none of these — it is never awaited, its pipes are never
/// drained — so it goes through [`CommandRunner::spawn_detached`] (a bare `bool`)
/// instead.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CommandOutcome {
    /// The command's terminal status (exit code / signalled).
    pub status: CommandStatus,
    /// The wall span the adapter measured across the awaited run — the same value
    /// its `(exit 0, <dur>)` narration line reports.
    pub elapsed: Duration,
    /// The command's output size: the stdout + stderr line count the drain threads
    /// already saw (see [`OutSize::Lines`]).
    pub out: OutSize,
}

impl CommandOutcome {
    /// A clean, instant, silent outcome — the mock/inline-double default and the
    /// neutral value for the paths that measure nothing (timeout/disconnect).
    pub fn ok() -> Self {
        Self {
            status: CommandStatus::ok(),
            elapsed: Duration::ZERO,
            out: OutSize::Lines(0),
        }
    }
}

/// Runs a shell command line in the run's context.
///
/// The interpreter runs the command line verbatim and supplies the [`RunContext`]
/// (working directory + `extra_env`); the adapter runs the line through a shell.
pub trait CommandRunner {
    /// Run `cmd` in `ctx`, returning its terminal status, measured duration, and
    /// output line count as a [`CommandOutcome`].
    fn run(&self, cmd: &str, ctx: &RunContext) -> CommandOutcome;

    /// Spawn `cmd` as a detached background child through the same tracked spawn
    /// chokepoint and return immediately, without waiting for it (ADR-0040). The
    /// child is registered under the run token like every spawn (so `kill_all`
    /// can reap it) but is never joined here. Returns `true` iff the spawn itself
    /// succeeded; the adapter owns the one-line `[BG]`/`[ERR]` narration.
    ///
    /// A `bool` (not [`CommandStatus`]) because there is no exit code to observe —
    /// the only fact is "did it launch?" (ADR-0040 OQ4).
    fn spawn_detached(&self, cmd: &str, ctx: &RunContext) -> bool;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_status_success_only_on_zero() {
        assert!(CommandStatus::ok().succeeded());
        assert!(!CommandStatus::code(1).succeeded());
        assert!(!CommandStatus::signalled().succeeded());
    }

    #[test]
    fn was_signalled_only_for_a_signalled_status() {
        assert!(CommandStatus::signalled().was_signalled());
        assert!(!CommandStatus::ok().was_signalled());
        assert!(!CommandStatus::code(1).was_signalled());
    }

    #[test]
    fn outcome_nests_the_status_unchanged() {
        // The widened seam wraps `CommandStatus` verbatim: `succeeded()` /
        // `was_signalled()` read through the nested status exactly as before, so
        // `Guard::Cmd` truthiness is untouched.
        let failed = CommandOutcome {
            status: CommandStatus::code(1),
            ..CommandOutcome::ok()
        };
        assert!(!failed.status.succeeded());
        assert!(!failed.status.was_signalled());
        assert!(CommandOutcome::ok().status.succeeded());
    }
}
