//! The due-journal seam: the port a time trigger records when its service is next due
//! through, so a schedule survives the daemon not running (`run_missed`): one missed
//! occurrence is made up, and an `interval` restart stops resetting the countdown. It
//! speaks in remaining wait, never an epoch, so the engine gains no third notion of time.

use std::sync::Arc;
use std::time::Duration;

/// A trigger's binding to the shared [`DueJournal`] plus its own `owner`.
#[derive(Clone)]
pub struct DueTracker {
    journal: Arc<dyn DueJournal>,
    owner: String,
}

impl std::fmt::Debug for DueTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DueTracker")
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

impl DueTracker {
    /// Binds `journal` to `owner` (the service name).
    pub fn new(journal: Arc<dyn DueJournal>, owner: impl Into<String>) -> Self {
        Self {
            journal,
            owner: owner.into(),
        }
    }

    /// This owner's recorded remaining wait: [`Duration::ZERO`] once the instant has passed,
    /// `None` when nothing is recorded.
    #[must_use]
    pub fn due_in(&self) -> Option<Duration> {
        self.journal.due_in(&self.owner)
    }

    /// Records this owner as next due `gap` from now.
    pub fn set_due_in(&self, gap: Duration) {
        self.journal.set_due_in(&self.owner, gap);
    }
}

/// The durable "when is this owner next due" record, as a remaining wait against the
/// host's wall clock. Every method is infallible to the caller: a journal I/O fault must
/// never disturb a run.
pub trait DueJournal: Send + Sync {
    /// `owner`'s recorded remaining wait: [`Duration::ZERO`] once the instant has
    /// passed, `None` when nothing is recorded.
    fn due_in(&self, owner: &str) -> Option<Duration>;

    /// Records `owner` as next due `gap` from now.
    fn set_due_in(&self, owner: &str, gap: Duration);

    /// Forgets `owner`'s record, so the next arm anchors a fresh period.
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
            self.due.lock().unwrap().insert(owner.to_owned(), gap);
        }

        fn clear(&self, owner: &str) {
            self.calls.lock().unwrap().push(format!("clear:{owner}"));
            self.due.lock().unwrap().remove(owner);
        }
    }

    /// Every call carries the bound owner, never a bare gap, and the records are
    /// owner-scoped: `instances` copies and two unrelated timed services share one journal,
    /// so one's arm write (or clear) must never move the other's due instant, even when
    /// both are due the same gap.
    #[test]
    fn trackers_over_one_journal_forward_under_their_own_owner() {
        let journal = Arc::new(RecordingJournal::default());
        let report = DueTracker::new(Arc::clone(&journal) as Arc<dyn DueJournal>, "reports.1");
        let sweep = DueTracker::new(Arc::clone(&journal) as Arc<dyn DueJournal>, "reports.2");

        assert_eq!(report.due_in(), None, "nothing recorded yet");
        report.set_due_in(Duration::from_secs(60));
        sweep.set_due_in(Duration::from_secs(60));
        report.set_due_in(Duration::ZERO);
        assert_eq!(report.due_in(), Some(Duration::ZERO));
        assert_eq!(
            sweep.due_in(),
            Some(Duration::from_secs(60)),
            "one owner's re-anchor must not move another's record",
        );
        assert_eq!(
            journal.calls(),
            vec![
                "due_in:reports.1",
                "set:reports.1:60s",
                "set:reports.2:60s",
                "set:reports.1:0s",
                "due_in:reports.1",
                "due_in:reports.2",
            ],
        );

        // A clear is owner-scoped too: the stop edge must not wipe a sibling.
        journal.clear("reports.1");
        assert_eq!(report.due_in(), None);
        assert_eq!(sweep.due_in(), Some(Duration::from_secs(60)));
    }
}
