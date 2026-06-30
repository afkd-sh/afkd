//! The clock seam: the only source of time in the engine.
//!
//! The trait here is a boundary the pure engine calls but never satisfies
//! itself: the real wall clock lives in the effectful adapter crate, and the
//! tests fake it. Keeping the definition here (and the implementation there)
//! makes everything timing-related go through a seam the tests control.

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
    /// Wait up to `dur`, returning early as [`WaitOutcome::Interrupted`] if
    /// `stop` is signalled meanwhile.
    fn wait(&self, dur: Duration, stop: &StopToken) -> WaitOutcome;
}
