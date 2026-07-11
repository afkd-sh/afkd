//! The claim-journal seam (ADR-0059): the port a forge trigger records its
//! **in-flight** claimed work through, so a crash mid-fire is recoverable.
//!
//! A forge trigger claims a unit (an issue/PR) on the remote — a label + assignee —
//! then runs its `on_trigger` body. If the process dies **between** the claim and the
//! run's completion, the remote claim is leaked: the unit stays labelled and is never
//! re-picked (ADR-0058 recorded this gap). This seam closes it. The trigger
//! [`claim`](ClaimJournal::claim)s a unit when it wins it and
//! [`release`](ClaimJournal::release)s it when the fire finishes; on the next start
//! the trigger reads [`in_flight`](ClaimJournal::in_flight) — the units a **previous**
//! run left claimed but never completed — and releases those on the remote so they are
//! retried from the top (release-and-retry, not resume).
//!
//! Like [`Reporter`](crate::report::Reporter) and [`LogSink`](crate::log::LogSink),
//! the trait is defined here (pure engine — it names no filesystem) and satisfied by
//! an effectful adapter (the app's file-backed journal), so a trigger stays vendor-
//! and OS-blind. `owner` scopes the keys to one service (a service has one trigger),
//! so two services' claims never collide in the shared journal.

use std::sync::Arc;

/// A trigger's binding to the shared [`ClaimJournal`] plus its own `owner` (the
/// service name), bundled so a forge trigger carries one optional field and calls
/// `claim`/`release`/`in_flight` without repeating the owner. Cheap to clone (an
/// `Arc` + a `String`).
#[derive(Clone)]
pub struct ClaimTracker {
    journal: Arc<dyn ClaimJournal>,
    owner: String,
}

impl ClaimTracker {
    /// Bind `journal` to `owner` (the service name).
    pub fn new(journal: Arc<dyn ClaimJournal>, owner: impl Into<String>) -> Self {
        Self {
            journal,
            owner: owner.into(),
        }
    }

    /// Record `key` as in-flight for this trigger's owner.
    pub fn claim(&self, key: &str) {
        self.journal.claim(&self.owner, key);
    }

    /// Record `key` as finished for this trigger's owner.
    pub fn release(&self, key: &str) {
        self.journal.release(&self.owner, key);
    }

    /// This owner's crash-victim keys (a previous run's leftover claims).
    pub fn in_flight(&self) -> Vec<String> {
        self.journal.in_flight(&self.owner)
    }
}

/// Split a `unit_key` of the shape `<full-name>#<number>` (e.g. `acme/widgets#42`)
/// into its `full_name` and `number` — the shape a forge trigger reconstructs a
/// release call from at reap time. `None` if the key is not that shape. Vendor-blind
/// (it names no forge type), so it lives beside the port every vendor calls it from.
pub fn split_unit_key(key: &str) -> Option<(&str, u64)> {
    let (full_name, number) = key.rsplit_once('#')?;
    if full_name.is_empty() {
        return None;
    }
    let number: u64 = number.parse().ok()?;
    Some((full_name, number))
}

/// The port a forge trigger records its in-flight claimed units through (ADR-0059).
///
/// `owner` is the service name (unique per trigger); `key` is the trigger's
/// `unit_key` (e.g. `owner/repo#42`). Every method is best-effort and infallible from
/// the caller's view — a journal I/O fault must never disturb a fire, so failures are
/// swallowed by the implementation.
pub trait ClaimJournal: Send + Sync {
    /// Record that `key` is now in-flight for `owner` (the trigger just won the claim).
    fn claim(&self, owner: &str, key: &str);

    /// Record that `key` finished for `owner` (the fire completed — success, failure,
    /// or panic — so the process is no longer in-flight on it).
    fn release(&self, owner: &str, key: &str);

    /// The keys `owner` had in-flight when this process started but has not since
    /// [`release`](Self::release)d — the crash victims of a previous run, to be
    /// released on the remote and retried. Returns a **frozen** startup snapshot minus
    /// anything since reaped, so a claim made *this* run is never returned (and thus a
    /// live claim is never reaped, even after a config reload rebuilds the trigger).
    fn in_flight(&self, owner: &str) -> Vec<String>;
}
