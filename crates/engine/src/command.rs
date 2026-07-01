//! The command seam: running a shell command line in a run's context.
//!
//! The trait here is a boundary the pure engine calls but never satisfies
//! itself: real process work lives in the effectful adapter crate. Keeping the
//! definition here (and the implementation there) makes the dependency arrow
//! physically prevent effectful code from leaking into the interpreter.

use crate::context::RunContext;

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
}

/// Runs a shell command line in the run's context.
///
/// The interpreter runs the command line verbatim and supplies the [`RunContext`]
/// (working directory + `extra_env`); the adapter runs the line through a shell.
pub trait CommandRunner {
    /// Run `cmd` in `ctx`, returning its terminal status.
    fn run(&self, cmd: &str, ctx: &RunContext) -> CommandStatus;

    /// Spawn `cmd` as a detached background child through the same tracked spawn
    /// chokepoint and return immediately, without waiting for it (ADR-0040). The
    /// child is registered under the run token like every spawn (so `kill_all`
    /// can reap it) but is never joined here. Returns `true` iff the spawn itself
    /// succeeded; the adapter owns the one-line `[ BG ]`/`[ ERR ]` narration.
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
}
