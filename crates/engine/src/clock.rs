//! The clock seam: the only source of time in the engine, faked in tests.

use std::time::{Duration, Instant};

use crate::sync::StopToken;

/// How an interruptible [`Clock::wait`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    /// The requested duration elapsed.
    Elapsed,
    /// A stop was signalled before the duration elapsed.
    Interrupted,
}

/// A fakeable clock: the only source of time in the engine.
pub trait Clock {
    /// The current instant.
    fn now(&self) -> Instant;
    /// Waits up to `dur`, returning early as [`WaitOutcome::Interrupted`] if
    /// `stop` is signalled meanwhile.
    fn wait(&self, dur: Duration, stop: &StopToken) -> WaitOutcome;
}
