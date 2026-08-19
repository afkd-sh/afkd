//! The **session key → codex thread id** map, `~/.local/state/afkd/codex-sessions.json`.
//!
//! Codex mints its own conversation ids and, unlike claude, cannot be told one — so
//! resuming a conversation across fires means afkd remembering the id it saw. That
//! map is the provider's business, as ADR-0067 anticipated for exactly this worker
//! (`docs/adr/0067-reusable-agent-sessions.md:92-97`); it is **not** an amendment to
//! claude's "no key→uuid map is ever persisted", which describes claude's own
//! derivation and stays true.
//!
//! The file sits beside the daemon's other per-home state — `lock`, `status.json`,
//! `claims.json` (ADR-0059 §7) — and the one-daemon-per-home run lock makes it
//! single-writer, exactly as the claim journal already assumes.
//!
//! **Uncached, read-modify-write.** Unlike [`FileClaimJournal`], this holds no
//! in-memory map: a config reload builds a *new* router and hence a new store, so a
//! cached map could clobber a concurrent fire's entry with a stale snapshot. The file
//! is tiny and touched at most twice per fire, so re-reading costs nothing.
//!
//! [`FileClaimJournal`]: https://docs.rs/afkd-app
//!
//! Every fault degrades to "cold": a missing, unreadable or garbled file reads as an
//! empty map, and a write that fails is dropped. A lost entry costs one cold start,
//! never a failed run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The key → thread-id map backing an agent's `session` setting.
pub struct SessionStore {
    /// The JSON file the map persists to; `None` on a build with no resolvable afkd
    /// home (and on the hermetic `validate`/`doctor` build, which never fires) —
    /// every lookup then misses and nothing is ever written.
    path: Option<PathBuf>,
    /// Serializes the read-modify-write in [`record`](SessionStore::record) against
    /// this process's other fires, so two services recording at once do not lose an
    /// entry between the read and the write.
    write: Mutex<()>,
}

impl SessionStore {
    /// A store persisting to `path`, or a permanently-empty one when `path` is `None`.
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

    /// Record `thread_id` under `key`, best-effort.
    ///
    /// Read-modify-write under the store's mutex, then an atomic write (sibling temp
    /// file + rename) so a concurrent reader never sees a half-written file. Recording
    /// the id a resume already carried is idempotent.
    pub(crate) fn record(&self, key: &str, thread_id: &str) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let _guard = self.write.lock().unwrap_or_else(|p| p.into_inner());
        let mut map = read_map(path);
        if map.get(key).map(String::as_str) == Some(thread_id) {
            return;
        }
        map.insert(key.to_string(), thread_id.to_string());
        write_map(path, &map);
    }
}

/// Read the map at `path`; a missing, unreadable or garbled file is an empty map.
fn read_map(path: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|body| serde_json::from_str(&body).ok())
        .unwrap_or_default()
}

/// Write `map` to `path` atomically (sibling temp file + rename), best-effort — every
/// error is dropped, since the worst case is one cold start.
///
/// A deliberate local copy of the app's `write_atomic_json`, which is `pub(crate)` to
/// `afkd-app` and out of reach from a vendor crate; the six lines are cheaper than
/// widening a wiring-crate API to a provider. Pretty-printed with a trailing newline,
/// like `claims.json`, so an operator can `cat` it.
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
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_at(dir.path());
        assert_eq!(store.get("svc/bot/card-42"), None, "cold before any record");

        store.record("svc/bot/card-42", "0199a213-81c0-7800-8aa1-bbab2a035a53");
        assert_eq!(
            store.get("svc/bot/card-42").as_deref(),
            Some("0199a213-81c0-7800-8aa1-bbab2a035a53")
        );
        // The on-disk shape an operator reads: pretty JSON, one entry per key, with a
        // trailing newline (the `claims.json` idiom).
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.ends_with("}\n"), "trailing newline: {body:?}");
        assert!(body.contains("\n  \"svc/bot/card-42\""), "pretty: {body:?}");
    }

    #[test]
    fn a_reload_from_the_same_path_sees_the_recorded_id() {
        // "The map survives a daemon restart": a *second* store over the same path —
        // what a config reload (a new router, a new store) or a restart builds — reads
        // the entry the first one recorded, because nothing is cached in memory.
        let dir = tempfile::tempdir().unwrap();
        let (first, path) = store_at(dir.path());
        first.record("svc/bot/card-42", "thread-1");

        let reloaded = SessionStore::at(Some(path));
        assert_eq!(
            reloaded.get("svc/bot/card-42").as_deref(),
            Some("thread-1"),
            "a freshly-built store reads the persisted entry"
        );
    }

    #[test]
    fn a_missing_or_garbled_file_is_empty_not_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_at(dir.path());
        // Missing.
        assert_eq!(store.get("k"), None);
        // Garbled — a half-written or hand-edited file must not fault a fire.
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

    #[test]
    fn the_temp_file_is_consumed_and_keys_hold_adversarial_text() {
        // The rename consumed the sibling temp (no `.json.tmp` litter), and a key
        // carrying a namespaced service, unicode and a `/`-bearing thread round-trips
        // through the JSON exactly — the realistic shape of `<service>/<agent>/<key>`.
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_at(dir.path());
        let key = "afkd::selfdev/デプロイ bot/groom-cards/1OW0pvbF#2";
        store.record(key, "0199a213-81c0-7800-8aa1-bbab2a035a53");
        assert_eq!(
            store.get(key).as_deref(),
            Some("0199a213-81c0-7800-8aa1-bbab2a035a53")
        );
        assert!(
            !path.with_extension("json.tmp").exists(),
            "the rename should have consumed the temp file"
        );
    }

    #[test]
    fn recording_the_same_id_twice_is_idempotent() {
        // A resume re-records the id it just used; the file must not churn.
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_at(dir.path());
        store.record("k", "t-1");
        let first = std::fs::read_to_string(&path).unwrap();
        store.record("k", "t-1");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        // A *different* id for the same key replaces it (a cold-start after a miss).
        store.record("k", "t-2");
        assert_eq!(store.get("k").as_deref(), Some("t-2"));
    }
}
