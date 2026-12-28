//! The file-backed due journal for `run_missed`: persists each opted-in timed service's next
//! due instant to `due.json`, so its schedule survives the daemon not running. The engine port
//! speaks in remaining waits; this is the one place that converts to absolute instants and
//! back, and a passed instant reads back as zero, the "a run fell due while afkd was down"
//! signal. Owners the config no longer names are pruned at load, so a retired pool copy
//! neither grows the file nor bequeaths its instant; the prune writes only when it dropped
//! something. One journal per process, like the per-home lock.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use afkd_engine::duejournal::DueJournal;
use afkd_engine::sync::lock;

/// The process-wide due journal; unset on the `validate` and `doctor` builds.
static DUE_JOURNAL: OnceLock<Arc<dyn DueJournal>> = OnceLock::new();

/// Installs the process due journal; a second install is ignored.
pub(crate) fn set_due_journal(journal: Arc<dyn DueJournal>) {
    let _ = DUE_JOURNAL.set(journal);
}

/// The installed process due journal, if any.
pub(crate) fn current_due_journal() -> Option<Arc<dyn DueJournal>> {
    DUE_JOURNAL.get().cloned()
}

/// A file-backed [`DueJournal`] persisting to a per-home JSON file.
#[derive(Debug)]
pub(crate) struct FileDueJournal {
    path: PathBuf,
    /// `owner` → the epoch-ms instant it is next due.
    due: Mutex<BTreeMap<String, u64>>,
}

impl FileDueJournal {
    /// Loads the journal at `path`, keeping only `known_owners`. A missing or garbled file is
    /// an empty journal, never a fault.
    #[must_use]
    pub(crate) fn load(path: PathBuf, known_owners: &[String]) -> Self {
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
            let due = lock(&journal.due).clone();
            journal.flush(&due);
        }
        journal
    }

    /// Persists the map atomically and best-effort, pretty for an operator's `cat`.
    fn flush(&self, due: &BTreeMap<String, u64>) {
        crate::atomic::write_pretty_json(&self.path, due);
    }
}

impl DueJournal for FileDueJournal {
    fn due_in(&self, owner: &str) -> Option<Duration> {
        let due = lock(&self.due);
        let at_ms = *due.get(owner)?;
        // A passed instant is zero, never a negative gap.
        Some(Duration::from_millis(
            at_ms.saturating_sub(afkd_wire::status::now_ms()),
        ))
    }

    fn set_due_in(&self, owner: &str, gap: Duration) {
        let mut due = lock(&self.due);
        let at_ms = afkd_wire::status::now_ms().saturating_add(gap.as_millis() as u64);
        due.insert(owner.to_owned(), at_ms);
        let snapshot = due.clone();
        drop(due);
        self.flush(&snapshot);
    }

    fn clear(&self, owner: &str) {
        let mut due = lock(&self.due);
        if due.remove(owner).is_none() {
            // The common case, every stop of a `run_missed`-free service: write nothing.
            return;
        }
        let snapshot = due.clone();
        drop(due);
        self.flush(&snapshot);
    }
}

/// Parses a journal map; one unreadable entry poisons the whole file, since a due instant we
/// cannot read is not one to guess at.
fn parse(s: &str) -> Option<BTreeMap<String, u64>> {
    serde_json::from_str(s).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The owners a real journal holds: a namespaced service, an `instances` copy (the
    /// `.1` spelling), and a unicode name — the shapes a service name really takes, so
    /// the JSON keys are not all ASCII single-word placeholders.
    fn owners() -> Vec<String> {
        ["afkd.reports", "reports.1", "デプロイ"]
            .into_iter()
            .map(String::from)
            .collect()
    }

    #[test]
    fn a_recorded_gap_round_trips_and_a_passed_one_reads_zero() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("due.json");

        let journal = FileDueJournal::load(path.clone(), &owners());
        assert_eq!(journal.due_in("afkd.reports"), None, "nothing recorded yet");
        journal.set_due_in("afkd.reports", Duration::from_secs(3600));
        journal.set_due_in("デプロイ", Duration::from_secs(30));

        // A fresh journal over the same file reads the same remaining back — the whole
        // point of the record. The gap shrinks by the (sub-second) test runtime, so assert
        // a window rather than an exact equality.
        let reloaded = FileDueJournal::load(path, &owners());
        let remaining = reloaded.due_in("afkd.reports").expect("recorded");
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

        // The make-up signal: an instant already behind us is `ZERO` (run now), never a
        // wrapped-around huge gap. Seeded as a raw epoch, the way a daemon that was down
        // for an hour leaves it.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("due.json");
        let past = afkd_wire::status::now_ms() - 3_600_000;
        std::fs::write(&path, format!("{{\"afkd.reports\":{past}}}")).expect("seed");

        let journal = FileDueJournal::load(path, &owners());
        assert_eq!(journal.due_in("afkd.reports"), Some(Duration::ZERO));
    }

    #[test]
    fn a_missing_or_garbled_journal_is_empty_not_a_fault() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let missing = FileDueJournal::load(dir.path().join("nope.json"), &owners());
        assert_eq!(missing.due_in("afkd.reports"), None);

        // A half-written file (a crashed write), a structurally-wrong value (a string
        // where an epoch belongs), and a non-object top level: each loads empty and the
        // journal is still usable afterwards.
        for (name, body) in [
            ("cut-short.json", "{\"afkd.reports\": 17"),
            ("wrong-type.json", "{\"afkd.reports\": \"soon\"}"),
            ("not-an-object.json", "[1, 2, 3]"),
            ("empty.json", ""),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, body).expect("seed");
            let journal = FileDueJournal::load(path, &owners());
            assert_eq!(journal.due_in("afkd.reports"), None, "{name} loads empty");
            journal.set_due_in("afkd.reports", Duration::from_secs(60));
            assert!(
                journal.due_in("afkd.reports").is_some(),
                "{name} is usable after a garbled load",
            );
        }
    }

    #[test]
    fn a_load_prunes_absent_owners_and_otherwise_writes_nothing() {
        // A renamed service (or a retired pool copy) must not leave its record behind: the
        // file would grow unbounded, and a recycled name would inherit a stale due instant.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("due.json");
        let soon = afkd_wire::status::now_ms() + 60_000;
        std::fs::write(
            &path,
            format!("{{\"afkd.reports\":{soon},\"retired.7\":{soon},\"デプロイ\":{soon}}}"),
        )
        .expect("seed");

        let journal = FileDueJournal::load(path.clone(), &owners());
        assert!(journal.due_in("afkd.reports").is_some(), "a known owner");
        assert_eq!(journal.due_in("retired.7"), None, "an unknown owner");

        // The prune is persisted, not just in-memory — the growth bound is on disk.
        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(!on_disk.contains("retired.7"), "pruned on disk: {on_disk}");
        assert!(on_disk.contains("デプロイ"), "kept on disk: {on_disk}");

        // `run_missed false` everywhere is the common config: the daemon must leave the file
        // (and its absence) byte-identical. Asserted over both shapes — an existing file
        // whose owners are all known, and no file at all.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("due.json");
        let body = format!(
            "{{\"afkd.reports\":{}}}",
            afkd_wire::status::now_ms() + 60_000
        );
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
        journal.set_due_in("afkd.reports", Duration::from_secs(60));
        journal.set_due_in("reports.1", Duration::from_secs(60));

        journal.clear("afkd.reports");
        assert_eq!(journal.due_in("afkd.reports"), None, "forgotten");
        assert!(journal.due_in("reports.1").is_some(), "the sibling stands");

        // Stopping a service that never recorded anything must not touch the file.
        let before = std::fs::read_to_string(&path).expect("read");
        journal.clear("デプロイ");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), before);
    }
}
