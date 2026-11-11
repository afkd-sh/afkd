//! The claim-journal seam (ADR-0059): the port a unit-driven trigger records its in-flight
//! claimed work through. A process that dies between a remote claim and the run's end
//! would leak the claim, so on the next start the trigger releases every unit a previous
//! run left in flight and retries it from the top. `owner` scopes keys to one service.

use std::sync::Arc;

/// A trigger's binding to the shared [`ClaimJournal`] plus its own `owner`, so a trigger
/// calls the journal without repeating the owner.
#[derive(Clone)]
pub struct ClaimTracker {
    journal: Arc<dyn ClaimJournal>,
    owner: String,
}

impl std::fmt::Debug for ClaimTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaimTracker")
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

impl ClaimTracker {
    /// Binds `journal` to `owner` (the service name).
    pub fn new(journal: Arc<dyn ClaimJournal>, owner: impl Into<String>) -> Self {
        Self {
            journal,
            owner: owner.into(),
        }
    }

    /// Records `key` as in-flight for this trigger's owner.
    pub fn claim(&self, key: &str) {
        self.journal.claim(&self.owner, key);
    }

    /// Records `key` as finished for this trigger's owner.
    pub fn release(&self, key: &str) {
        self.journal.release(&self.owner, key);
    }

    /// Records `key` as in-flight and reapable: the run is over but the unit's terminal state
    /// never reached the remote.
    pub fn abandon(&self, key: &str) {
        self.journal.abandon(&self.owner, key);
    }

    /// This owner's crash-victim keys.
    #[must_use]
    pub fn in_flight(&self) -> Vec<String> {
        self.journal.in_flight(&self.owner)
    }
}

/// The port a unit-driven trigger records its in-flight claimed units through. Every method is
/// infallible to the caller: a journal I/O fault must never disturb a run.
pub trait ClaimJournal: Send + Sync {
    /// Records that `key` is now in-flight for `owner`.
    fn claim(&self, owner: &str, key: &str);

    /// Records that `key` finished for `owner` and its terminal state reached the remote.
    fn release(&self, owner: &str, key: &str);

    /// The run finished but its terminal state never reached the remote: keep `key`
    /// in-flight and expose it to this process's reaper too, so recovery is retried on the
    /// next poll. The one exception to `in_flight`'s frozen snapshot, safe because the run is
    /// already over.
    fn abandon(&self, owner: &str, key: &str);

    /// The keys `owner` had in-flight when this process started and has not released: a
    /// frozen startup snapshot, so a claim made this run, even across a reload, is never
    /// reaped.
    fn in_flight(&self, owner: &str) -> Vec<String>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// A recording [`ClaimJournal`]: it keeps the in-flight set per owner (as the
    /// app's file-backed journal does) and logs every call verbatim, so a test can
    /// assert both the effect and the exact `(owner, key)` the tracker bound.
    #[derive(Default)]
    struct RecordingJournal {
        calls: Mutex<Vec<String>>,
        held: Mutex<BTreeMap<String, Vec<String>>>,
    }

    impl RecordingJournal {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ClaimJournal for RecordingJournal {
        fn claim(&self, owner: &str, key: &str) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("claim:{owner}:{key}"));
            self.held
                .lock()
                .unwrap()
                .entry(owner.to_owned())
                .or_default()
                .push(key.to_owned());
        }

        fn release(&self, owner: &str, key: &str) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("release:{owner}:{key}"));
            if let Some(keys) = self.held.lock().unwrap().get_mut(owner) {
                keys.retain(|k| k != key);
            }
        }

        fn abandon(&self, owner: &str, key: &str) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("abandon:{owner}:{key}"));
            let mut held = self.held.lock().unwrap();
            let keys = held.entry(owner.to_owned()).or_default();
            if !keys.iter().any(|k| k == key) {
                keys.push(key.to_owned());
            }
        }

        fn in_flight(&self, owner: &str) -> Vec<String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("in_flight:{owner}"));
            self.held
                .lock()
                .unwrap()
                .get(owner)
                .cloned()
                .unwrap_or_default()
        }
    }

    /// Every call carries the bound owner, never a bare key, and the in-flight sets are
    /// owner-scoped: two services share the journal, so a reap by one must never release
    /// the other's live claim, even when both hold the *same* unit key.
    #[test]
    fn trackers_over_one_journal_forward_under_their_own_owner() {
        let journal = Arc::new(RecordingJournal::default());
        let triage =
            ClaimTracker::new(Arc::clone(&journal) as Arc<dyn ClaimJournal>, "afkd.triage");
        let develop = ClaimTracker::new(
            Arc::clone(&journal) as Arc<dyn ClaimJournal>,
            "afkd.develop",
        );

        triage.claim("acme/widgets#42");
        develop.claim("acme/widgets#42");
        develop.claim("acme/widgets#43");
        // An undelivered terminal lifecycle: the key stays in-flight, and a second
        // abandon of the same key does not duplicate the entry.
        triage.abandon("acme/widgets#42");
        triage.abandon("acme/widgets#42");
        assert_eq!(triage.in_flight(), vec!["acme/widgets#42".to_owned()]);

        // Reaping `triage`'s claim leaves `develop`'s identically-keyed one standing.
        triage.release("acme/widgets#42");
        assert_eq!(triage.in_flight(), [] as [String; 0]);
        assert_eq!(
            develop.in_flight(),
            vec!["acme/widgets#42".to_owned(), "acme/widgets#43".to_owned()],
            "one owner's release must not reap another's claim",
        );
        assert_eq!(
            journal.calls(),
            vec![
                "claim:afkd.triage:acme/widgets#42",
                "claim:afkd.develop:acme/widgets#42",
                "claim:afkd.develop:acme/widgets#43",
                "abandon:afkd.triage:acme/widgets#42",
                "abandon:afkd.triage:acme/widgets#42",
                "in_flight:afkd.triage",
                "release:afkd.triage:acme/widgets#42",
                "in_flight:afkd.triage",
                "in_flight:afkd.develop",
            ],
        );
    }
}
