//! The due-journal seam: the port a **time** trigger records "when is this service
//! next due" through, so a schedule survives the daemon not running (`catch_up`).
//!
//! A timed service's cadence otherwise lives entirely in one process's memory: an
//! `interval` re-anchors its period the moment it arms, and the wall-clock kinds
//! re-read `civil_now` each beat and so skip any instant that passed while afkd was
//! down. With `catch_up` set on its trigger, a service's next-due instant is recorded
//! here and restored on the next arm, which buys exactly two things: one missed
//! occurrence is made up (at most one, whatever the gap — ADR-0016 §4's single pending
//! slot stands), and an `interval` restart stops resetting the countdown.
//!
//! Like [`ClaimJournal`](crate::claimjournal::ClaimJournal), the trait is defined here
//! (pure engine — it names no filesystem) and satisfied by an effectful adapter (the
//! app's file-backed journal), so a trigger stays OS-blind. It speaks in **remaining
//! wait**, never an epoch: the engine gains no third notion of time (`Clock` stays
//! monotonic, `WallClock` calendar-only) and the adapter owns the epoch arithmetic.
//! `owner` scopes the record to one service (a service has one trigger), so two
//! services never collide in the shared journal.

use std::sync::Arc;
use std::time::Duration;

/// A trigger's binding to the shared [`DueJournal`] plus its own `owner` (the service
/// name), bundled so a timed trigger carries one optional field and calls
/// `due_in`/`set_due_in` without repeating the owner. Cheap to clone (an `Arc` + a
/// `String`), mirroring [`ClaimTracker`](crate::claimjournal::ClaimTracker).
#[derive(Clone)]
pub struct DueTracker {
    journal: Arc<dyn DueJournal>,
    owner: String,
}

impl DueTracker {
    /// Bind `journal` to `owner` (the service name).
    pub fn new(journal: Arc<dyn DueJournal>, owner: impl Into<String>) -> Self {
        Self {
            journal,
            owner: owner.into(),
        }
    }

    /// This owner's recorded remaining wait ([`Duration::ZERO`] once the instant has
    /// passed, `None` when nothing is recorded).
    pub fn due_in(&self) -> Option<Duration> {
        self.journal.due_in(&self.owner)
    }

    /// Record this owner as next due `gap` from now.
    pub fn set_due_in(&self, gap: Duration) {
        self.journal.set_due_in(&self.owner, gap);
    }
}

/// The durable "when is this owner next due" record, as a **remaining wait** measured
/// against the host's wall clock; the adapter owns the epoch arithmetic.
///
/// `owner` is the service name (unique per trigger). Every method is best-effort and
/// infallible from the caller's view — a journal I/O fault must never disturb a fire,
/// so failures are swallowed by the implementation.
pub trait DueJournal: Send + Sync {
    /// `owner`'s recorded remaining wait: [`Duration::ZERO`] once the instant has
    /// passed, `None` when nothing is recorded.
    fn due_in(&self, owner: &str) -> Option<Duration>;

    /// Record `owner` as next due `gap` from now.
    fn set_due_in(&self, owner: &str, gap: Duration);

    /// Forget `owner`'s record (an operator stop, a retired pool copy) — the next arm
    /// then anchors a fresh period rather than making a run up.
    fn clear(&self, owner: &str);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// A recording [`DueJournal`]: it keeps the recorded gap per owner (as the app's
    /// file-backed journal does, minus the epoch arithmetic) and logs every call
    /// verbatim, so a test can assert both the effect and the exact owner the tracker
    /// bound.
    #[derive(Default)]
    struct RecordingJournal {
        calls: Mutex<Vec<String>>,
        due: Mutex<BTreeMap<String, Duration>>,
    }

    impl RecordingJournal {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl DueJournal for RecordingJournal {
        fn due_in(&self, owner: &str) -> Option<Duration> {
            self.calls.lock().unwrap().push(format!("due_in:{owner}"));
            self.due.lock().unwrap().get(owner).copied()
        }

        fn set_due_in(&self, owner: &str, gap: Duration) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("set:{owner}:{}s", gap.as_secs()));
            self.due.lock().unwrap().insert(owner.to_string(), gap);
        }

        fn clear(&self, owner: &str) {
            self.calls.lock().unwrap().push(format!("clear:{owner}"));
            self.due.lock().unwrap().remove(owner);
        }
    }

    #[test]
    fn a_tracker_forwards_every_call_under_its_bound_owner() {
        let journal = Arc::new(RecordingJournal::default());
        let tracker = DueTracker::new(Arc::clone(&journal) as Arc<dyn DueJournal>, "afkd::report");

        assert_eq!(tracker.due_in(), None, "nothing recorded yet");
        tracker.set_due_in(Duration::from_secs(3600));
        assert_eq!(tracker.due_in(), Some(Duration::from_secs(3600)));

        assert_eq!(
            journal.calls(),
            vec![
                "due_in:afkd::report",
                "set:afkd::report:3600s",
                "due_in:afkd::report",
            ],
            "every call carries the bound owner, never a bare gap",
        );
    }

    #[test]
    fn two_trackers_over_one_journal_keep_separate_records() {
        // The owner-scoping the doc comment promises: `instances` copies and two
        // unrelated timed services share one journal, so one's arm write must never
        // move the other's due instant — including when both are due the same gap.
        let journal = Arc::new(RecordingJournal::default()) as Arc<dyn DueJournal>;
        let report = DueTracker::new(Arc::clone(&journal), "reports+1");
        let sweep = DueTracker::new(Arc::clone(&journal), "reports+2");

        report.set_due_in(Duration::from_secs(60));
        sweep.set_due_in(Duration::from_secs(60));
        report.set_due_in(Duration::ZERO);

        assert_eq!(report.due_in(), Some(Duration::ZERO));
        assert_eq!(
            sweep.due_in(),
            Some(Duration::from_secs(60)),
            "one owner's re-anchor must not move another's record",
        );

        // A clear is owner-scoped too — the stop edge must not wipe a sibling.
        journal.clear("reports+1");
        assert_eq!(report.due_in(), None);
        assert_eq!(sweep.due_in(), Some(Duration::from_secs(60)));
    }

    #[test]
    fn a_cloned_tracker_writes_through_to_the_same_journal_and_owner() {
        // "Cheap to clone (an `Arc` + a `String`)", made observable: a clone writes
        // through to the same journal under the same owner, which is what lets a
        // trigger hand a copy to its drive loop without the record landing under a
        // different (or empty) owner.
        let journal = Arc::new(RecordingJournal::default());
        let tracker = DueTracker::new(Arc::clone(&journal) as Arc<dyn DueJournal>, "afkd::report");
        let clone = tracker.clone();
        clone.set_due_in(Duration::from_secs(90));
        assert_eq!(tracker.due_in(), Some(Duration::from_secs(90)));
    }
}
