//! The file-backed claim journal: persists the in-flight keys of unit-driven triggers to
//! `claims.json`, so a crash mid-run is recoverable. At load it freezes the persisted set as the
//! crash victims, and [`in_flight`](FileClaimJournal::in_flight) answers from that snapshot, so a
//! claim made this run is never reaped, even by a trigger a reload rebuilt. The one writer that
//! grows it is [`abandon`](FileClaimJournal::abandon), for a unit whose run is already over but
//! whose terminal state never reached the remote. One journal per process, like the per-home
//! lock. Owner keys are case-folded, so renaming a service's case reads the same journal back.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use afkd_engine::claimjournal::ClaimJournal;
use afkd_engine::sync::lock;
use afkd_lang::fold_name;

/// The process-wide claim journal; unset on the `validate` and `doctor` builds.
static CLAIM_JOURNAL: OnceLock<Arc<dyn ClaimJournal>> = OnceLock::new();

/// Installs the process claim journal; a second install is ignored.
pub(crate) fn set_claim_journal(journal: Arc<dyn ClaimJournal>) {
    let _ = CLAIM_JOURNAL.set(journal);
}

/// The installed process claim journal, if any.
pub(crate) fn current_claim_journal() -> Option<Arc<dyn ClaimJournal>> {
    CLAIM_JOURNAL.get().cloned()
}

/// A file-backed [`ClaimJournal`] persisting to a per-home JSON file.
#[derive(Debug)]
pub struct FileClaimJournal {
    path: PathBuf,
    inner: Mutex<Inner>,
}

/// The journal's state: the live in-flight set, and the victim snapshot frozen at load.
#[derive(Debug)]
struct Inner {
    /// The current in-flight keys per owner, persisted.
    live: BTreeMap<String, BTreeSet<String>>,
    /// A copy of `live` at load, minus anything reaped since; `claim` never touches it.
    victims: BTreeMap<String, BTreeSet<String>>,
}

impl FileClaimJournal {
    /// Loads the journal at `path`, freezing the loaded set as the victims. A missing or
    /// garbled file is an empty journal, never a fault.
    #[must_use]
    pub fn load(path: PathBuf) -> Self {
        let live = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| parse(&s))
            .unwrap_or_default();
        let victims = live.clone();
        Self {
            path,
            inner: Mutex::new(Inner { live, victims }),
        }
    }

    /// Persists the live set atomically and best-effort, pretty for an operator's `cat`.
    fn flush(&self, live: &BTreeMap<String, BTreeSet<String>>) {
        crate::atomic::write_pretty_json(&self.path, live);
    }
}

impl ClaimJournal for FileClaimJournal {
    fn claim(&self, owner: &str, key: &str) {
        let mut inner = lock(&self.inner);
        inner
            .live
            .entry(fold_name(owner))
            .or_default()
            .insert(key.to_owned());
        let live = inner.live.clone();
        drop(inner);
        self.flush(&live);
    }

    fn release(&self, owner: &str, key: &str) {
        let mut inner = lock(&self.inner);
        let owner = fold_name(owner);
        if let Some(keys) = inner.live.get_mut(&owner) {
            keys.remove(key);
            if keys.is_empty() {
                inner.live.remove(&owner);
            }
        }
        // A released unit must not be reaped again on a later re-arm.
        if let Some(keys) = inner.victims.get_mut(&owner) {
            keys.remove(key);
            if keys.is_empty() {
                inner.victims.remove(&owner);
            }
        }
        let live = inner.live.clone();
        drop(inner);
        self.flush(&live);
    }

    fn abandon(&self, owner: &str, key: &str) {
        let mut inner = lock(&self.inner);
        // `live` so it is a victim again after a restart, `victims` so this process's reaper
        // retries it on the next beat.
        inner
            .live
            .entry(fold_name(owner))
            .or_default()
            .insert(key.to_owned());
        inner
            .victims
            .entry(fold_name(owner))
            .or_default()
            .insert(key.to_owned());
        let live = inner.live.clone();
        drop(inner);
        self.flush(&live);
    }

    fn in_flight(&self, owner: &str) -> Vec<String> {
        let inner = lock(&self.inner);
        inner
            .victims
            .get(&fold_name(owner))
            .map(|keys| keys.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// Parses a journal map; `None` on any structural fault, treated as empty.
fn parse(s: &str) -> Option<BTreeMap<String, BTreeSet<String>>> {
    let value: serde_json::Value = serde_json::from_str(s).ok()?;
    let obj = value.as_object()?;
    let mut map = BTreeMap::new();
    for (owner, keys) in obj {
        let set: BTreeSet<String> = keys
            .as_array()?
            .iter()
            .filter_map(|k| k.as_str().map(str::to_owned))
            .collect();
        map.insert(owner.clone(), set);
    }
    Some(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_flight_is_the_frozen_startup_snapshot_plus_abandoned_keys() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("claims.json");
        // Seed a previous run's leftover: `svc` was mid-run on `r#1` when it crashed.
        std::fs::write(&path, r#"{"svc":["acme/r#1"]}"#).expect("seed");

        let journal = FileClaimJournal::load(path.clone());
        // A claim made THIS run is live but not a victim.
        journal.claim("svc", "acme/r#2");
        let victims = journal.in_flight("svc");
        assert_eq!(
            victims,
            vec!["acme/r#1".to_owned()],
            "only the crash victim"
        );

        // Releasing the victim (reaped) drops it from the snapshot; the live claim stays.
        journal.release("svc", "acme/r#1");
        assert!(journal.in_flight("svc").is_empty(), "victim reaped");
        // The live set persisted still holds the this-run claim.
        let reloaded = FileClaimJournal::load(path);
        assert_eq!(reloaded.in_flight("svc"), vec!["acme/r#2".to_owned()]);

        // The one deliberate exception to the frozen snapshot: a unit whose terminal
        // lifecycle never reached the remote is grown into `victims`, so this process's
        // own reaper retries it — while a plain claim beside it stays invisible.
        let path = dir.path().join("abandoned.json");
        let journal = FileClaimJournal::load(path.clone());

        journal.claim("svc", "acme/r#1");
        journal.claim("svc", "acme/r#2");
        assert!(
            journal.in_flight("svc").is_empty(),
            "a plain claim is not a victim of its own run"
        );

        journal.abandon("svc", "acme/r#1");
        assert_eq!(
            journal.in_flight("svc"),
            vec!["acme/r#1".to_owned()],
            "only the abandoned key is reapable",
        );

        // It persisted too, so a restart still names it — the abandon is not a
        // memory-only marker that a crash before the retry would lose.
        let reloaded = FileClaimJournal::load(path);
        assert_eq!(
            reloaded.in_flight("svc"),
            vec!["acme/r#1".to_owned(), "acme/r#2".to_owned()],
            "after a restart both are ordinary crash victims",
        );

        // A successful retry clears both sets, so the key is never reaped twice.
        journal.release("svc", "acme/r#1");
        assert_eq!(journal.in_flight("svc"), [] as [String; 0]);
    }

    #[test]
    fn a_case_rename_reads_back_its_own_in_flight_claims() {
        // The rename this survives: `service afkd.develop` becomes `Afkd.Develop` between
        // one process and the next, and the units it had in flight must still be reapable.
        // The owner is a name, so the persisted key folds — otherwise the restart looks for
        // `Afkd.Develop` in a file that says `afkd.develop` and every claim is orphaned.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("claims.json");
        let journal = FileClaimJournal::load(path.clone());
        journal.claim("Afkd.Develop", "acme/r#1");
        journal.claim("afkd.develop", "acme/r#2");

        // A restart under the third spelling reads both back as its crash victims.
        let restarted = FileClaimJournal::load(path.clone());
        assert_eq!(
            restarted.in_flight("AFKD.DEVELOP"),
            vec!["acme/r#1".to_owned(), "acme/r#2".to_owned()],
        );
        // The file itself carries one folded owner, not two — a second key would be the
        // orphaned corpus in miniature.
        let written = std::fs::read_to_string(&path).expect("the journal persisted");
        assert!(written.contains("\"afkd.develop\""), "{written}");
        assert!(!written.contains("Afkd.Develop"), "{written}");

        // …and a release under yet another spelling clears them.
        restarted.release("afkd.Develop", "acme/r#1");
        restarted.release("AFKD.develop", "acme/r#2");
        assert_eq!(restarted.in_flight("Afkd.Develop"), [] as [String; 0]);

        // A non-ASCII owner folds through the same seam.
        let journal = FileClaimJournal::load(dir.path().join("wide.json"));
        journal.claim("MÜNCHEN.Bereitstellung", "acme/r#3");
        journal.abandon("münchen.bereitstellung", "acme/r#3");
        assert_eq!(
            journal.in_flight("München.Bereitstellung"),
            vec!["acme/r#3".to_owned()]
        );
    }

    #[test]
    fn the_written_journal_is_pretty_and_round_trips() {
        // A realistic journal: >1 owner, an owner holding >1 key, and the `#`/`/`
        // chars the journal really stores inside key strings — written over a file that
        // did not exist, which loads as empty rather than a fault.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("claims.json");
        let journal = FileClaimJournal::load(path.clone());
        assert_eq!(journal.in_flight("svc"), [] as [String; 0]);
        let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        map.insert(
            "svc".to_owned(),
            ["acme/r#1".to_owned(), "acme/r#2".to_owned()]
                .into_iter()
                .collect(),
        );
        map.insert(
            "other".to_owned(),
            ["widgets#7".to_owned()].into_iter().collect(),
        );

        for (owner, keys) in &map {
            for key in keys {
                journal.claim(owner, key);
            }
        }

        let s = std::fs::read_to_string(&path).expect("the journal persisted");
        assert!(s.ends_with('\n'), "claims.json ends with a newline");
        assert!(
            s.contains("\n  \""),
            "claims.json is pretty (2-space-indented keys); s=\n{s}"
        );
        // Structural round-trip: pretty output parses back to the same map (not a
        // pinned string), and the `#`/`/` chars survive verbatim.
        assert_eq!(parse(&s).expect("pretty claims parses"), map);
    }
}
