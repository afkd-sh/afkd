//! The session key → codex thread id map, `codex-sessions.json` in the afkd home. Codex
//! mints its own conversation ids and cannot be told one, so resuming means remembering
//! the id it reported. The one-daemon-per-home lock makes it single-writer. It is
//! uncached, read-modify-write: a reload builds a new store, so a cached map could
//! clobber a concurrent run's entry, and the file is tiny. Every fault degrades to a cold
//! start, never a failed run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The key → thread-id map backing an agent's `session` setting.
#[derive(Debug)]
pub struct SessionStore {
    /// The JSON file the map persists to; `None` on a home-less build, where every lookup
    /// misses and nothing is written.
    path: Option<PathBuf>,
    /// Serializes the read-modify-write against this process's other runs, so two services
    /// recording at once lose no entry.
    write: Mutex<()>,
}

impl SessionStore {
    /// A store persisting to `path`, or a permanently-empty one when `path` is `None`.
    #[must_use]
    pub fn at(path: Option<PathBuf>) -> Self {
        Self {
            path,
            write: Mutex::new(()),
        }
    }

    /// The thread id recorded for `key`, or `None` when there is none (a cold start).
    pub(crate) fn get(&self, key: &str) -> Option<String> {
        read_map(self.path.as_deref()?).remove(key)
    }

    /// Records `thread_id` under `key`, best-effort, read-modify-write under the mutex then
    /// written atomically.
    pub(crate) fn record(&self, key: &str, thread_id: &str) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let _guard = afkd_engine::sync::lock(&self.write);
        let mut map = read_map(path);
        if map.get(key).map(String::as_str) == Some(thread_id) {
            return;
        }
        map.insert(key.to_owned(), thread_id.to_owned());
        write_map(path, &map);
    }
}

/// Reads the map at `path`; a missing, unreadable or garbled file is an empty map.
fn read_map(path: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|body| serde_json::from_str(&body).ok())
        .unwrap_or_default()
}

/// Writes `map` to `path` atomically, best-effort, pretty-printed so an operator can `cat`
/// it. A local copy of the app's `write_atomic_json`, which a vendor crate cannot reach.
fn write_map(path: &Path, map: &BTreeMap<String, String>) {
    let Ok(mut body) = serde_json::to_string_pretty(map) else {
        return;
    };
    body.push('\n');
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store over a fresh temp file (the file itself does not exist yet — the
    /// first-run shape).
    fn store_at(dir: &Path) -> (SessionStore, PathBuf) {
        let path = dir.join("codex-sessions.json");
        (SessionStore::at(Some(path.clone())), path)
    }

    #[test]
    fn records_and_reads_back_a_thread_id() {
        // The realistic shape of `<service>/<agent>/<key>`: a packaged service, unicode
        // and a `/`-bearing claim.
        let key = "afkd.selfdev/デプロイ bot/groom-cards/1OW0pvbF#2";
        let thread = "0199a213-81c0-7800-8aa1-bbab2a035a53";
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_at(dir.path());
        assert_eq!(store.get(key), None, "cold before any record");

        store.record(key, thread);
        assert_eq!(store.get(key).as_deref(), Some(thread));
        // The on-disk shape an operator reads: pretty JSON with a trailing newline
        // (the `claims.json` idiom), and the rename consumed the sibling temp file.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{{\n  \"{key}\": \"{thread}\"\n}}\n")
        );
        assert!(!path.with_extension("json.tmp").exists());
        // The map survives a restart: a second store over the same path — what a
        // config reload or a restart builds — reads it, because nothing is cached.
        let reloaded = SessionStore::at(Some(path));
        assert_eq!(reloaded.get(key).as_deref(), Some(thread));
        // A different id for the same key replaces it (a cold start after a miss).
        store.record(key, "t-2");
        assert_eq!(reloaded.get(key).as_deref(), Some("t-2"));
    }

    #[test]
    fn a_missing_or_garbled_file_is_empty_not_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_at(dir.path());
        // Missing.
        assert_eq!(store.get("k"), None);
        // Garbled — a half-written or hand-edited file must not fault a run.
        std::fs::write(&path, "{not json at all").unwrap();
        assert_eq!(store.get("k"), None);
        // ...and a record over the garbage still lands, replacing it wholesale.
        store.record("k", "t-9");
        assert_eq!(store.get("k").as_deref(), Some("t-9"));
    }

    #[test]
    fn a_pathless_store_is_always_cold_and_writes_nothing() {
        // The `validate`/`doctor` build (and a home-less deploy): every lookup misses
        // and `record` is a no-op — never a fault, never a file.
        let store = SessionStore::at(None);
        store.record("svc/bot/card-42", "thread-1");
        assert_eq!(store.get("svc/bot/card-42"), None);
    }

    #[test]
    fn a_concurrent_writers_entry_is_not_clobbered() {
        // The read-modify-write contract, and the reason this store is uncached: B
        // records behind A's back (the file gains an entry A never saw), then A
        // records. Both entries must survive — a cached map would have written A's
        // stale snapshot over B's entry.
        let dir = tempfile::tempdir().unwrap();
        let (a, path) = store_at(dir.path());
        a.record("svc/bot/card-1", "thread-a");

        let b = SessionStore::at(Some(path.clone()));
        b.record("svc/bot/card-2", "thread-b");

        a.record("svc/bot/card-3", "thread-c");
        let map = read_map(&path);
        assert_eq!(
            map.get("svc/bot/card-1").map(String::as_str),
            Some("thread-a")
        );
        assert_eq!(
            map.get("svc/bot/card-2").map(String::as_str),
            Some("thread-b")
        );
        assert_eq!(
            map.get("svc/bot/card-3").map(String::as_str),
            Some("thread-c")
        );
    }
}
