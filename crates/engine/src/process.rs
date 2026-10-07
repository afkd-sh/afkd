//! The process-group seam: the forced-shutdown hook over tracked child groups.
//!
//! The trait here is a boundary the pure engine calls but never satisfies
//! itself: the real child process-group adapter (which names `std::process` and
//! the OS) lives in the effectful adapter crate. Keeping the definition here makes
//! the dependency arrow physically prevent effectful code from leaking into the
//! supervisor.

use std::time::Duration;

/// The process-group control hook the pure engine drives: cut one run's group
/// short on a deadline, or signal every tracked group at once on forced shutdown.
pub trait ProcessGroups {
    /// Stop every group registered under `token`, or a token derived from it
    /// ([`RunToken::covers`](crate::context::RunToken::covers)), with the escalating
    /// signal sequence — the per-agent deadline cut-short path (ADR-0006 OQ1: the
    /// engine races each worker against its typed timeout and calls this on expiry).
    fn kill_group(&self, token: &str);

    /// `killpg(SIGKILL)` every group under `token`, or a token derived from it
    /// ([`RunToken::covers`](crate::context::RunToken::covers)), **immediately** — no
    /// escalation grace. The operator-confirmed manual force-stop path
    /// (`ServiceControl::Force`, ADR-0026): the escalation ladder's first SIGINT
    /// and its multi-second grace is exactly the window in which a killed agent
    /// finishes its side effect (a mail-send, a commit), so Force skips it and
    /// goes straight to SIGKILL. This differs from [`Self::kill_group`] only in
    /// urgency — it signals the **same** tracked groups, not a second registry.
    fn kill_group_now(&self, token: &str);

    /// SIGTERM every group registered under `token`, or a token derived from it, and
    /// SIGKILL those still there after `grace`; returns once they are gone. A
    /// cancelled `parallel` branch's path (lang-v2 §7.7): its commands and agents run
    /// under the branch's own token, so the ladder reaches nothing else.
    fn terminate_group(&self, token: &str, grace: Duration);

    /// `killpg(SIGKILL)` every tracked group so no child outlives the parent.
    fn kill_all(&self);

    /// Whether `service` launched a **detached** group that is still alive — a bot an
    /// `on_start` keeps running outside afkd (ADR-0040). A graceful quit asks it once, at
    /// the quit, to stop such a service only after every other one (ADR-0026's 2026-10-07
    /// amendment). `false` by default: a registry that tracks no detached launch has none.
    fn keeps_detached_alive(&self, service: &str) -> bool {
        let _ = service;
        false
    }
}
