//! The file-backed due journal (`catch_up`): the effectful
//! [`DueJournal`](afkd_engine::duejournal::DueJournal) adapter a headless run installs,
//! persisting each opted-in timed service's **next-due instant** to
//! `~/.local/state/afkd/due.json` so its schedule survives the daemon not running.
//!
//! **The epoch lives here.** The port speaks in *remaining wait* so the engine gains no
//! third notion of time; this adapter is the only place that turns a gap into an absolute
//! instant and back, through [`crate::status::now_ms`]. A recorded instant that has passed
//! reads back as [`Duration::ZERO`] — the trigger's "one run fell due while afkd was down"
//! signal — and an unrecorded owner reads back `None`.
//!
//! **Pruned at load.** Only owners named by the loaded config survive the load, so a
//! renamed service or a retired `instances auto` pool copy cannot grow the file unbounded
//! (and a recycled `pool.1` never inherits the retired copy's due instant). The prune
//! flushes only when it actually dropped something, so a config with no stale owners —
//! including every `catch_up`-free config — leaves the file byte-identical.
//!
//! **Process-global.** A run installs one journal for the whole process (via
//! [`set_due_journal`]); the four time-trigger factories read it ([`current_due_journal`])
//! and bind a tracker per service, and the supervisor takes the same handle to clear a
//! record at the stop edge. This mirrors [`crate::claims`] — the per-home journal, like
//! the per-home lock, has exactly one writer.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use afkd_engine::duejournal::DueJournal;

/// The process-wide due journal a headless run installs. Unset on the hermetic
/// `validate` / `doctor` build, so nothing is ever read or written there.
static DUE_JOURNAL: OnceLock<Arc<dyn DueJournal>> = OnceLock::new();

/// Install the process due journal (idempotent; a second install is ignored). Called
/// once by `run_headless` before the services are built.
pub(crate) fn set_due_journal(journal: Arc<dyn DueJournal>) {
    let _ = DUE_JOURNAL.set(journal);
}

/// The installed process due journal, if any — read by the four time-trigger factories to
/// bind a `catch_up` service's tracker, and by `run_headless` to hand the supervisor the
/// same handle. `None` off the headless run path.
pub(crate) fn current_due_journal() -> Option<Arc<dyn DueJournal>> {
    DUE_JOURNAL.get().cloned()
}

/// A file-backed [`DueJournal`] persisting to a per-home JSON file.
#[derive(Debug)]
pub struct FileDueJournal {
    path: PathBuf,
    /// `owner` → the epoch-ms instant that owner is next due. Guarded by a plain mutex:
    /// every access is a map lookup plus (on a write) one small atomic file write.
    due: Mutex<BTreeMap<String, u64>>,
}

impl FileDueJournal {
    /// Load (or start empty) the journal at `path`, keeping only the owners in
    /// `known_owners`. A missing/garbled file is an empty journal (a first run, or a
    /// corrupt file we decline to trust) — never a fault. The pruned map is flushed only
    /// when an entry was actually dropped, so an unchanged config writes nothing.
    pub fn load(path: PathBuf, known_owners: &[String]) -> Self {
        let mut due = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| parse(&s))
            .unwrap_or_default();
        let before = due.len();
        due.retain(|owner, _| known_owners.iter().any(|known| known == owner));
        let pruned = due.len() != before;
        let journal = Self {
            path,
            due: Mutex::new(due),
        };
        if pruned {
            let due = journal
                .due
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            journal.flush(&due);
        }
        journal
    }

    /// Persist the map to `path` atomically (temp + rename), best-effort.
    fn flush(&self, due: &BTreeMap<String, u64>) {
        let json = serialize(due);
        crate::atomic::write_atomic_json(&self.path, json.as_bytes());
    }
}

impl DueJournal for FileDueJournal {
    fn due_in(&self, owner: &str) -> Option<Duration> {
        let due = self.due.lock().unwrap_or_else(|p| p.into_inner());
        let at_ms = *due.get(owner)?;
        // A passed instant is `ZERO`, never a negative gap: that is the trigger's
        // "one run fell due while afkd was down" signal.
        Some(Duration::from_millis(
            at_ms.saturating_sub(crate::status::now_ms()),
        ))
    }

    fn set_due_in(&self, owner: &str, gap: Duration) {
        let mut due = self.due.lock().unwrap_or_else(|p| p.into_inner());
        let at_ms = crate::status::now_ms().saturating_add(gap.as_millis() as u64);
        due.insert(owner.to_string(), at_ms);
        let snapshot = due.clone();
        drop(due);
        self.flush(&snapshot);
    }

    fn clear(&self, owner: &str) {
        let mut due = self.due.lock().unwrap_or_else(|p| p.into_inner());
        if due.remove(owner).is_none() {
            // Nothing recorded for this owner: the overwhelmingly common case (every stop
            // of a `catch_up`-free service goes through here), so it must not write.
            return;
        }
        let snapshot = due.clone();
        drop(due);
        self.flush(&snapshot);
    }
}

/// Serialize the journal map to `{ "<owner>": <epoch-ms>, … }`.
fn serialize(due: &BTreeMap<String, u64>) -> String {
    let obj: serde_json::Map<String, serde_json::Value> = due
        .iter()
        .map(|(owner, at_ms)| (owner.clone(), serde_json::Value::from(*at_ms)))
        .collect();
    // Pretty-print: an operator `cat`s due.json to see when each timer is next due. Fall
    // back to compact on the can't-happen serialize error (the flush is best-effort), and
    // end with a newline; `parse` reads via `from_str`, which ignores it.
    let value = serde_json::Value::Object(obj);
    let mut s = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
    s.push('\n');
    s
}

/// Parse a journal map from JSON (`None` on any structural fault, treated as empty). A
/// single non-numeric entry poisons the whole file rather than being skipped: a due
/// instant we cannot read is not one we should guess at.
fn parse(s: &str) -> Option<BTreeMap<String, u64>> {
    let value: serde_json::Value = serde_json::from_str(s).ok()?;
    let obj = value.as_object()?;
    let mut due = BTreeMap::new();
    for (owner, at_ms) in obj {
        due.insert(owner.clone(), at_ms.as_u64()?);
    }
    Some(due)
}

/// The path the file journal persists to, `~/.local/state/afkd/due.json` — a thin wrapper
/// over [`crate::state_path`] so `run_headless` names it in one place.
pub(crate) fn journal_path() -> Option<PathBuf> {
    crate::state_path(crate::paths::DUE_JOURNAL_FILENAME).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The owners a real journal holds: a namespaced service, an `instances` copy (the
    /// `.1` spelling), and a unicode name — the shapes a service name really takes, so
    /// the JSON keys are not all ASCII single-word placeholders.
    fn owners() -> Vec<String> {
        ["afkd::reports", "reports.1", "デプロイ"]
            .into_iter()
            .map(String::from)
            .collect()
    }

    #[test]
    fn a_recorded_gap_round_trips_through_a_real_file() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("due.json");

        let journal = FileDueJournal::load(path.clone(), &owners());
        assert_eq!(
            journal.due_in("afkd::reports"),
            None,
            "nothing recorded yet"
        );
        journal.set_due_in("afkd::reports", Duration::from_secs(3600));
        journal.set_due_in("デプロイ", Duration::from_secs(30));

        // A fresh journal over the same file reads the same remaining back — the whole
        // point of the record. The gap shrinks by the (sub-second) test runtime, so assert
        // a window rather than an exact equality.
        let reloaded = FileDueJournal::load(path, &owners());
        let remaining = reloaded.due_in("afkd::reports").expect("recorded");
        assert!(
            remaining <= Duration::from_secs(3600)
                && remaining > Duration::from_secs(3600) - Duration::from_secs(5),
            "an hour out, minus the test's own runtime; got {remaining:?}",
        );
        assert!(reloaded.due_in("デプロイ").is_some(), "unicode owner keys");
        assert_eq!(
            reloaded.due_in("reports.1"),
            None,
            "an owner with no record reads None, not ZERO",
        );
    }

    #[test]
    fn a_passed_instant_reads_back_as_zero() {
        // The make-up signal: an instant already behind us is `ZERO` (run now), never a
        // wrapped-around huge gap. Seeded as a raw epoch, the way a daemon that was down
        // for an hour leaves it.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("due.json");
        let past = crate::status::now_ms() - 3_600_000;
        std::fs::write(&path, format!("{{\"afkd::reports\":{past}}}")).expect("seed");

        let journal = FileDueJournal::load(path, &owners());
        assert_eq!(journal.due_in("afkd::reports"), Some(Duration::ZERO));
    }

    #[test]
    fn a_missing_or_garbled_journal_is_empty_not_a_fault() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let missing = FileDueJournal::load(dir.path().join("nope.json"), &owners());
        assert_eq!(missing.due_in("afkd::reports"), None);

        // A half-written file (a crashed write), a structurally-wrong value (a string
        // where an epoch belongs), and a non-object top level: each loads empty and the
        // journal is still usable afterwards.
        for (name, body) in [
            ("cut-short.json", "{\"afkd::reports\": 17"),
            ("wrong-type.json", "{\"afkd::reports\": \"soon\"}"),
            ("not-an-object.json", "[1, 2, 3]"),
            ("empty.json", ""),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, body).expect("seed");
            let journal = FileDueJournal::load(path, &owners());
            assert_eq!(journal.due_in("afkd::reports"), None, "{name} loads empty");
            journal.set_due_in("afkd::reports", Duration::from_secs(60));
            assert!(
                journal.due_in("afkd::reports").is_some(),
                "{name} is usable after a garbled load",
            );
        }
    }

    #[test]
    fn an_owner_absent_from_the_config_is_pruned_at_load() {
        // A renamed service (or a retired pool copy) must not leave its record behind: the
        // file would grow unbounded, and a recycled name would inherit a stale due instant.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("due.json");
        let soon = crate::status::now_ms() + 60_000;
        std::fs::write(
            &path,
            format!("{{\"afkd::reports\":{soon},\"retired.7\":{soon},\"デプロイ\":{soon}}}"),
        )
        .expect("seed");

        let journal = FileDueJournal::load(path.clone(), &owners());
        assert!(journal.due_in("afkd::reports").is_some(), "a known owner");
        assert_eq!(journal.due_in("retired.7"), None, "an unknown owner");

        // The prune is persisted, not just in-memory — the growth bound is on disk.
        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(!on_disk.contains("retired.7"), "pruned on disk: {on_disk}");
        assert!(on_disk.contains("デプロイ"), "kept on disk: {on_disk}");
    }

    #[test]
    fn a_load_with_nothing_to_prune_writes_nothing() {
        // `catch_up no` everywhere is the common config: the daemon must leave the file
        // (and its absence) byte-identical. Asserted over both shapes — an existing file
        // whose owners are all known, and no file at all.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("due.json");
        let body = format!("{{\"afkd::reports\":{}}}", crate::status::now_ms() + 60_000);
        std::fs::write(&path, &body).expect("seed");

        let _ = FileDueJournal::load(path.clone(), &owners());
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            body,
            "an unchanged config must not rewrite the file",
        );

        let absent = dir.path().join("absent.json");
        let _ = FileDueJournal::load(absent.clone(), &owners());
        assert!(!absent.exists(), "an empty load creates no file");
    }

    #[test]
    fn a_clear_is_owner_scoped_and_silent_when_there_is_nothing_to_forget() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("due.json");
        let journal = FileDueJournal::load(path.clone(), &owners());
        journal.set_due_in("afkd::reports", Duration::from_secs(60));
        journal.set_due_in("reports.1", Duration::from_secs(60));

        journal.clear("afkd::reports");
        assert_eq!(journal.due_in("afkd::reports"), None, "forgotten");
        assert!(journal.due_in("reports.1").is_some(), "the sibling stands");

        // Stopping a service that never recorded anything must not touch the file.
        let before = std::fs::read_to_string(&path).expect("read");
        journal.clear("デプロイ");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), before);
    }

    #[test]
    fn the_write_is_atomic_and_replaces_a_longer_file_wholesale() {
        // The `atomic.rs` idiom, asserted at this journal's own seam: the temp sibling is
        // consumed by the rename, and a *shorter* map (after clearing a long unicode
        // owner) leaves no tail of the previous, longer write behind.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("due.json");
        let journal = FileDueJournal::load(path.clone(), &owners());
        for owner in owners() {
            journal.set_due_in(&owner, Duration::from_secs(3600));
        }
        assert!(
            !path.with_extension("json.tmp").exists(),
            "the rename consumed the temp file",
        );

        journal.clear("デプロイ");
        journal.clear("reports.1");
        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert_eq!(
            parse(&on_disk).expect("the shortened file parses").len(),
            1,
            "the shorter payload is the whole file: {on_disk}",
        );
        assert!(on_disk.ends_with('\n'), "due.json ends with a newline");
        assert!(
            on_disk.contains("\n  \""),
            "due.json is pretty (2-space-indented keys): {on_disk}",
        );
    }
}
