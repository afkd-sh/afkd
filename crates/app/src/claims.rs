//! The file-backed claim journal (ADR-0059): the effectful
//! [`ClaimJournal`](afkd_engine::claimjournal::ClaimJournal) adapter a headless run
//! installs, persisting the in-flight forge `unit_key`s to
//! `~/.local/state/afkd/claims.json` so a crash mid-run is recoverable.
//!
//! **Crash-victim snapshot.** On construction the journal loads the persisted set and
//! *freezes a copy* as the crash victims — the units a previous run left claimed but
//! never released. [`in_flight`](FileClaimJournal::in_flight) returns from that frozen
//! snapshot (minus anything since reaped), never the live set, so a claim made *this*
//! run is never reported as a victim — a config reload can rebuild a trigger and its
//! reap will still not touch a currently-running claim.
//! [`abandon`](FileClaimJournal::abandon) is the one deliberate exception: a unit whose
//! run is over but whose terminal state never reached the remote is grown *into* the
//! snapshot, so this process's own reaper retries the recovery on the next poll instead
//! of the wait falling to the next start. The guarantee survives because the key is
//! abandoned only after the run — by then it is a crash victim in all but the crash.
//!
//! **Process-global.** A run installs one journal for the whole process (via
//! [`set_claim_journal`]); the vendor forge factories read it ([`current_claim_journal`])
//! and hand it to each trigger. This mirrors the run-lock's process-singleton nature —
//! the per-home journal, like the per-home lock, has exactly one writer.
//!
//! **Owner keys are folded.** The top-level key is the trigger's owner — a service name —
//! and a name's identity ignores case, so the file side folds it
//! ([`afkd_lang::fold_name`]). Renaming `service afkd::develop` to `Afkd::Develop` then
//! reads the same journal back rather than orphaning every in-flight unit into an entry no
//! reaper can reach. The engine keeps handing the authored spelling; only the persisted key
//! folds.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use afkd_engine::claimjournal::ClaimJournal;
use afkd_lang::fold_name;

/// The process-wide claim journal a headless run installs (ADR-0059). Unset on the
/// hermetic `validate` / `doctor` build, so it never journals or reaps.
static CLAIM_JOURNAL: OnceLock<Arc<dyn ClaimJournal>> = OnceLock::new();

/// Install the process claim journal (idempotent; a second install is ignored). Called
/// once by `run_headless` before the services are built.
pub(crate) fn set_claim_journal(journal: Arc<dyn ClaimJournal>) {
    let _ = CLAIM_JOURNAL.set(journal);
}

/// The installed process claim journal, if any — read by the forge trigger factories
/// to wire each trigger's claim/release/reap. `None` off the headless run path.
pub(crate) fn current_claim_journal() -> Option<Arc<dyn ClaimJournal>> {
    CLAIM_JOURNAL.get().cloned()
}

/// A file-backed [`ClaimJournal`] persisting to a per-home JSON file.
#[derive(Debug)]
pub struct FileClaimJournal {
    path: PathBuf,
    inner: Mutex<Inner>,
}

/// The journal's mutable state: the `live` in-flight set (updated as claims come and
/// go) and the frozen `victims` snapshot taken at construction (drained as reaped).
#[derive(Debug)]
struct Inner {
    /// The current in-flight keys per owner — persisted; the source of truth for the
    /// next start's victim snapshot.
    live: BTreeMap<String, BTreeSet<String>>,
    /// The crash victims: a copy of `live` at construction, minus anything reaped since.
    /// `claim` never touches it, so this-run claims are never victims; `abandon` is the
    /// single writer that grows it, deliberately, for a key whose run is already over.
    victims: BTreeMap<String, BTreeSet<String>>,
}

impl FileClaimJournal {
    /// Load (or start empty) the journal at `path`, freezing the loaded set as the
    /// crash-victim snapshot. A missing/garbled file is an empty journal (a first run,
    /// or a corrupt file we decline to trust) — never a fault.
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

    /// Persist the live set to `path` atomically (temp + rename), best-effort.
    fn flush(&self, live: &BTreeMap<String, BTreeSet<String>>) {
        let json = serialize(live);
        crate::atomic::write_atomic_json(&self.path, json.as_bytes());
    }
}

impl ClaimJournal for FileClaimJournal {
    fn claim(&self, owner: &str, key: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .live
            .entry(fold_name(owner))
            .or_default()
            .insert(key.to_string());
        let live = inner.live.clone();
        drop(inner);
        self.flush(&live);
    }

    fn release(&self, owner: &str, key: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let owner = fold_name(owner);
        if let Some(keys) = inner.live.get_mut(&owner) {
            keys.remove(key);
            if keys.is_empty() {
                inner.live.remove(&owner);
            }
        }
        // Also drop it from the victim snapshot: a reaped (or normally-completed) unit
        // must not be reaped again on a later re-arm.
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
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        // Both sets: `live` so the key persists into `claims.json` and is a victim
        // again after a restart, `victims` so THIS process's reaper sees it on the
        // next beat rather than the recovery waiting for one.
        inner
            .live
            .entry(fold_name(owner))
            .or_default()
            .insert(key.to_string());
        inner
            .victims
            .entry(fold_name(owner))
            .or_default()
            .insert(key.to_string());
        let live = inner.live.clone();
        drop(inner);
        self.flush(&live);
    }

    fn in_flight(&self, owner: &str) -> Vec<String> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .victims
            .get(&fold_name(owner))
            .map(|keys| keys.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// Serialize the journal map to `{ "<owner>": ["<key>", …], … }`.
fn serialize(map: &BTreeMap<String, BTreeSet<String>>) -> String {
    let obj: serde_json::Map<String, serde_json::Value> = map
        .iter()
        .map(|(owner, keys)| {
            let arr: Vec<serde_json::Value> = keys
                .iter()
                .map(|k| serde_json::Value::from(k.clone()))
                .collect();
            (owner.clone(), serde_json::Value::from(arr))
        })
        .collect();
    // Pretty-print: an operator `cat`s claims.json to see who holds what. Fall
    // back to compact on the can't-happen serialize error (flush is best-effort),
    // and end with a newline; `parse` reads via `from_str`, which ignores it.
    let value = serde_json::Value::Object(obj);
    let mut s = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
    s.push('\n');
    s
}

/// Parse a journal map from JSON (`None` on any structural fault, treated as empty).
fn parse(s: &str) -> Option<BTreeMap<String, BTreeSet<String>>> {
    let value: serde_json::Value = serde_json::from_str(s).ok()?;
    let obj = value.as_object()?;
    let mut map = BTreeMap::new();
    for (owner, keys) in obj {
        let set: BTreeSet<String> = keys
            .as_array()?
            .iter()
            .filter_map(|k| k.as_str().map(ToString::to_string))
            .collect();
        map.insert(owner.clone(), set);
    }
    Some(map)
}

/// The path the file journal persists to, `~/.local/state/afkd/claims.json` — a thin wrapper
/// over [`crate::state_path`] so `run_headless` names it in one place.
pub(crate) fn journal_path() -> Option<PathBuf> {
    crate::state_path(crate::paths::CLAIM_JOURNAL_FILENAME).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_flight_returns_the_frozen_startup_victims_not_this_run_claims() {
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
            vec!["acme/r#1".to_string()],
            "only the crash victim"
        );

        // Releasing the victim (reaped) drops it from the snapshot; the live claim stays.
        journal.release("svc", "acme/r#1");
        assert!(journal.in_flight("svc").is_empty(), "victim reaped");
        // The live set persisted still holds the this-run claim.
        let reloaded = FileClaimJournal::load(path);
        assert_eq!(reloaded.in_flight("svc"), vec!["acme/r#2".to_string()]);
    }

    #[test]
    fn an_abandoned_key_is_both_live_and_a_victim() {
        // The one deliberate exception to the frozen snapshot: a unit whose terminal
        // lifecycle never reached the remote is grown into `victims`, so this process's
        // own reaper retries it — while a plain claim beside it stays invisible.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("claims.json");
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
            vec!["acme/r#1".to_string()],
            "only the abandoned key is reapable",
        );

        // It persisted too, so a restart still names it — the abandon is not a
        // memory-only marker that a crash before the retry would lose.
        let reloaded = FileClaimJournal::load(path);
        assert_eq!(
            reloaded.in_flight("svc"),
            vec!["acme/r#1".to_string(), "acme/r#2".to_string()],
            "after a restart both are ordinary crash victims",
        );

        // A successful retry clears both sets, so the key is never reaped twice.
        journal.release("svc", "acme/r#1");
        assert!(journal.in_flight("svc").is_empty());
    }

    #[test]
    fn a_case_rename_reads_back_its_own_in_flight_claims() {
        // The rename this survives: `service afkd::develop` becomes `Afkd::Develop` between
        // one process and the next, and the units it had in flight must still be reapable.
        // The owner is a name, so the persisted key folds — otherwise the restart looks for
        // `Afkd::Develop` in a file that says `afkd::develop` and every claim is orphaned.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("claims.json");
        let journal = FileClaimJournal::load(path.clone());
        journal.claim("Afkd::Develop", "acme/r#1");
        journal.claim("afkd::develop", "acme/r#2");

        // A restart under the third spelling reads both back as its crash victims.
        let restarted = FileClaimJournal::load(path.clone());
        assert_eq!(
            restarted.in_flight("AFKD::DEVELOP"),
            vec!["acme/r#1".to_string(), "acme/r#2".to_string()],
        );
        // The file itself carries one folded owner, not two — a second key would be the
        // orphaned corpus in miniature.
        let written = std::fs::read_to_string(&path).expect("the journal persisted");
        assert!(written.contains("\"afkd::develop\""), "{written}");
        assert!(!written.contains("Afkd::Develop"), "{written}");

        // …and a release under yet another spelling clears them.
        restarted.release("afkd::Develop", "acme/r#1");
        restarted.release("AFKD::develop", "acme/r#2");
        assert!(restarted.in_flight("Afkd::Develop").is_empty());

        // A non-ASCII owner folds through the same seam.
        let journal = FileClaimJournal::load(dir.path().join("wide.json"));
        journal.claim("MÜNCHEN::Bereitstellung", "acme/r#3");
        journal.abandon("münchen::bereitstellung", "acme/r#3");
        assert_eq!(
            journal.in_flight("München::Bereitstellung"),
            vec!["acme/r#3".to_string()]
        );
    }

    #[test]
    fn a_missing_journal_is_empty_not_a_fault() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let journal = FileClaimJournal::load(dir.path().join("nope.json"));
        assert!(journal.in_flight("svc").is_empty());
    }

    #[test]
    fn serialize_is_pretty_and_round_trips() {
        // A realistic journal: >1 owner, an owner holding >1 key, and the `#`/`/`
        // chars the journal really stores inside key strings.
        let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        map.insert(
            "svc".to_string(),
            ["acme/r#1".to_string(), "acme/r#2".to_string()]
                .into_iter()
                .collect(),
        );
        map.insert(
            "other".to_string(),
            ["widgets#7".to_string()].into_iter().collect(),
        );

        let s = serialize(&map);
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
