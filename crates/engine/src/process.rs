//! The process-group seam: the forced-shutdown hook over tracked child groups.
//!
//! The trait here is a boundary the pure engine calls but never satisfies
//! itself: the real child process-group adapter (which names `std::process` and
//! the OS) lives in the effectful adapter crate. Keeping the definition here makes
//! the dependency arrow physically prevent effectful code from leaking into the
//! supervisor.

/// The process-group control hook the pure engine drives: cut one run's group
/// short on a deadline, or signal every tracked group at once on forced shutdown.
pub trait ProcessGroups {
    /// Stop every group registered under `token` with the escalating signal
    /// sequence — the per-agent deadline cut-short path (ADR-0006 OQ1: the engine
    /// races each worker against its typed timeout and calls this on expiry).
    fn kill_group(&self, token: &str);

    /// `killpg(SIGKILL)` every tracked group so no child outlives the parent.
    fn kill_all(&self);
}
