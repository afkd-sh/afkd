//! The process-group seam: cutting tracked child groups short. The real adapter lives in
//! the effectful crate.

use std::time::Duration;

/// The process-group control hook the pure engine drives: cut one run's group
/// short on a deadline, or signal every tracked group at once on forced shutdown.
pub trait ProcessGroups {
    /// Stops every group under `token`, or a token derived from it, with the escalating signal
    /// sequence: the per-agent deadline path.
    fn kill_group(&self, token: &str);

    /// `killpg(SIGKILL)` every group under `token`, or a token derived from it, at once. For
    /// `Force`: the escalation's grace is exactly the window in which a killed agent finishes
    /// its side effect, such as sending mail.
    fn kill_group_now(&self, token: &str);

    /// SIGTERM every group under `token`, or a token derived from it, and SIGKILL those left
    /// after `grace`; returns once they are gone. A cancelled `parallel` branch's path.
    fn terminate_group(&self, token: &str, grace: Duration);

    /// `killpg(SIGKILL)` every tracked group so no child outlives the parent.
    fn kill_all(&self);

    /// Whether `service` launched a detached group that is still alive, so a graceful quit
    /// stops it after every other service.
    fn keeps_detached_alive(&self, service: &str) -> bool {
        let _ = service;
        false
    }
}
