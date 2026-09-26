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

    /// Record `key` as in-flight *and* reapable for this trigger's owner: the fire
    /// is over but the unit's terminal state never reached the remote.
    pub fn abandon(&self, key: &str) {
        self.journal.abandon(&self.owner, key);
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
    /// or panic — **and** its terminal state reached the remote, so the process is no
    /// longer in-flight on it).
    fn release(&self, owner: &str, key: &str);

    /// The fire finished but the unit's terminal state never reached the remote:
    /// keep `key` in-flight AND expose it to *this* process's reaper, so the
    /// recovery is retried on the next poll rather than waiting for a restart.
    ///
    /// The one deliberate exception to [`in_flight`](Self::in_flight)'s frozen
    /// snapshot: the guarantee it protects is that a live claim is never reaped, and
    /// an abandoned key's fire is already over — it is a crash victim in every
    /// respect but the crash. Idempotent, like the other two.
    fn abandon(&self, owner: &str, key: &str);

    /// The keys `owner` had in-flight when this process started but has not since
    /// [`release`](Self::release)d — the crash victims of a previous run, to be
    /// released on the remote and retried. Returns a **frozen** startup snapshot minus
    /// anything since reaped, so a claim made *this* run is never returned (and thus a
    /// live claim is never reaped, even after a config reload rebuilds the trigger).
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
                .entry(owner.to_string())
                .or_default()
                .push(key.to_string());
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
            let keys = held.entry(owner.to_string()).or_default();
            if !keys.iter().any(|k| k == key) {
                keys.push(key.to_string());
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

    /// The `<full-name>#<number>` shape a forge trigger reconstructs a release call
    /// from, over the keys real vendors mint: a namespaced repo, a deep group path
    /// (a group path nests arbitrarily), a unicode/emoji project name, and a `#` inside the
    /// name — which the **last**-separator split must resolve to the trailing number.
    #[test]
    fn split_unit_key_splits_a_real_key_at_the_last_separator() {
        assert_eq!(
            split_unit_key("acme/widgets#42"),
            Some(("acme/widgets", 42))
        );
        assert_eq!(
            split_unit_key("acme/platform/infra/deploy#1024"),
            Some(("acme/platform/infra/deploy", 1024))
        );
        assert_eq!(
            split_unit_key("äcme/wîdgets-🚀#7"),
            Some(("äcme/wîdgets-🚀", 7))
        );
        // A `#` inside the project name: the split takes the LAST one, so the number
        // is the trailing field and the name keeps its own separator.
        assert_eq!(
            split_unit_key("acme/wid#gets#42"),
            Some(("acme/wid#gets", 42))
        );
        // Boundary numbers round-trip: zero, a leading-zero field, and u64::MAX.
        assert_eq!(split_unit_key("acme/widgets#0"), Some(("acme/widgets", 0)));
        assert_eq!(
            split_unit_key("acme/widgets#007"),
            Some(("acme/widgets", 7))
        );
        assert_eq!(
            split_unit_key("acme/widgets#18446744073709551615"),
            Some(("acme/widgets", u64::MAX))
        );
    }

    /// Everything that is *not* that shape is `None` — never a fabricated name or a
    /// clamped number, since the reap call it feeds would then hit the wrong unit.
    #[test]
    fn split_unit_key_rejects_every_off_shape_key() {
        for key in [
            "",                                  // empty
            "acme/widgets",                      // no separator at all
            "#42",                               // empty full name
            "#",                                 // separator only
            "acme/widgets#",                     // empty number
            "acme/widgets#-1",                   // signed
            "acme/widgets#4.2",                  // not an integer
            "acme/widgets# 42",                  // padded — `parse` does not trim
            "acme/widgets#42x",                  // trailing junk
            "acme/widgets#18446744073709551616", // one past u64::MAX
        ] {
            assert_eq!(split_unit_key(key), None, "{key:?} must not split");
        }
    }

    #[test]
    fn a_tracker_forwards_every_call_under_its_bound_owner() {
        let journal = Arc::new(RecordingJournal::default());
        let tracker = ClaimTracker::new(
            Arc::clone(&journal) as Arc<dyn ClaimJournal>,
            "afkd::triage",
        );

        tracker.claim("acme/widgets#42");
        assert_eq!(tracker.in_flight(), vec!["acme/widgets#42".to_string()]);
        // An undelivered terminal lifecycle: the key stays in-flight, and a second
        // abandon of the same key does not duplicate the entry.
        tracker.abandon("acme/widgets#42");
        tracker.abandon("acme/widgets#42");
        assert_eq!(tracker.in_flight(), vec!["acme/widgets#42".to_string()]);
        tracker.release("acme/widgets#42");
        assert!(tracker.in_flight().is_empty());

        assert_eq!(
            journal.calls(),
            vec![
                "claim:afkd::triage:acme/widgets#42",
                "in_flight:afkd::triage",
                "abandon:afkd::triage:acme/widgets#42",
                "abandon:afkd::triage:acme/widgets#42",
                "in_flight:afkd::triage",
                "release:afkd::triage:acme/widgets#42",
                "in_flight:afkd::triage",
            ],
            "every call carries the bound owner, never a bare key",
        );
    }

    #[test]
    fn two_trackers_over_one_journal_do_not_see_each_others_claims() {
        // The owner-scoping the doc comment promises: two services share the journal,
        // so a reap by one must never release the other's live claim — including when
        // both hold the *same* unit key.
        let journal = Arc::new(RecordingJournal::default()) as Arc<dyn ClaimJournal>;
        let triage = ClaimTracker::new(Arc::clone(&journal), "afkd::triage");
        let develop = ClaimTracker::new(Arc::clone(&journal), "afkd::develop");

        triage.claim("acme/widgets#42");
        develop.claim("acme/widgets#42");
        develop.claim("acme/widgets#43");

        assert_eq!(triage.in_flight(), vec!["acme/widgets#42".to_string()]);
        assert_eq!(
            develop.in_flight(),
            vec!["acme/widgets#42".to_string(), "acme/widgets#43".to_string()]
        );

        // Reaping `triage`'s claim leaves `develop`'s identically-keyed one standing.
        triage.release("acme/widgets#42");
        assert!(triage.in_flight().is_empty());
        assert_eq!(
            develop.in_flight(),
            vec!["acme/widgets#42".to_string(), "acme/widgets#43".to_string()],
            "one owner's release must not reap another's claim",
        );
    }

    #[test]
    fn a_cloned_tracker_writes_through_to_the_same_journal_and_owner() {
        // The doc's "cheap to clone (an `Arc` + a `String`)" claim, made observable: a
        // clone writes through to the same journal under the same owner, which is what
        // lets a trigger hand a copy to its per-unit work without the copy's claims
        // landing under a different (or empty) owner.
        let journal = Arc::new(RecordingJournal::default());
        let tracker = ClaimTracker::new(
            Arc::clone(&journal) as Arc<dyn ClaimJournal>,
            "afkd::triage",
        );
        let clone = tracker.clone();
        clone.claim("acme/widgets#42");
        assert_eq!(tracker.in_flight(), vec!["acme/widgets#42".to_string()]);
    }
}
