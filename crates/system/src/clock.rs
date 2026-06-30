//! The real [`Clock`] adapter: an interruptible wait built on the engine's
//! [`StopToken`].
//!
//! The stop token already provides a `Condvar`-backed interruptible wait, so the
//! real clock is a thin delegation — flipping a service's token wakes its
//! pending interval wait at once during a graceful shutdown.

use std::time::{Duration, Instant};

use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::sync::StopToken;

/// A [`Clock`] reading the real monotonic clock and waiting on the stop token.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl SystemClock {
    /// The real system clock.
    pub fn new() -> Self {
        Self
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wait(&self, dur: Duration, stop: &StopToken) -> WaitOutcome {
        stop.wait_timeout(dur)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn already_stopped_returns_interrupted_at_once() {
        let clock = SystemClock::new();
        let stop = StopToken::new();
        stop.stop();
        assert_eq!(
            clock.wait(Duration::from_secs(3600), &stop),
            WaitOutcome::Interrupted
        );
    }

    #[test]
    fn now_reads_a_monotonic_instant() {
        let clock = SystemClock::new();
        let first = clock.now();
        let second = clock.now();
        // The monotonic clock never runs backwards.
        assert!(second >= first);
    }

    #[test]
    fn short_wait_elapses_without_a_stop() {
        let clock = SystemClock::new();
        let stop = StopToken::new();
        assert_eq!(
            clock.wait(Duration::from_millis(5), &stop),
            WaitOutcome::Elapsed
        );
    }
}
