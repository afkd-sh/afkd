//! The session key → codex thread id map, `codex-sessions.json` in the afkd home. Codex
//! mints its own conversation ids and cannot be told one, so resuming means remembering
//! the id it reported. The one-daemon-per-home lock leaves one process writing, and a
//! static lock serializes that process's stores. It is uncached, read-modify-write: a
//! reload builds a new store, so a cached map could clobber a concurrent run's entry, and
//! the file is tiny. Every fault degrades to a cold start, never a failed run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Serializes every store's read-modify-write in the process: a reload builds a new store
/// over the same file while runs on the old store still record, so a lock per instance
/// would let the two interleave.
static WRITE: Mutex<()> = Mutex::new(());

/// The directory, beside the store file, that holds one dir of rollouts per conversation.
pub const ROLLOUTS_DIR: &str = "codex-rollouts";

/// The key → thread-id map backing an agent's `session` setting.
#[derive(Debug)]
pub struct SessionStore {
    /// The JSON file the map persists to; `None` on a home-less build, where every lookup
    /// misses and nothing is written.
    path: Option<PathBuf>,
}

impl SessionStore {
    /// A store persisting to `path`, or a permanently-empty one when `path` is `None`.
    #[must_use]
    pub fn at(path: Option<PathBuf>) -> Self {
        Self { path }
    }

    /// Where the rollouts of the conversation stored under `key` live:
    /// `<store file's dir>/codex-rollouts/<sha256 of key>`, one dir per conversation, so no
    /// two keys share one. `None` for a pathless store. It names the dir and touches no disk.
    #[must_use]
    pub fn conversation_dir(&self, key: &str) -> Option<PathBuf> {
        let parent = self.path.as_deref()?.parent()?;
        Some(
            parent
                .join(ROLLOUTS_DIR)
                .join(afkd_lang::stdcore::hash::sha256_text(key)),
        )
    }

    /// The thread id recorded for `key`, or `None` when there is none (a cold start).
    pub(crate) fn get(&self, key: &str) -> Option<String> {
        read_map(self.path.as_deref()?).remove(key)
    }

    /// Records `thread_id` under `key`, best-effort, read-modify-write under the process-wide
    /// lock then written atomically.
    pub(crate) fn record(&self, key: &str, thread_id: &str) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let _guard = afkd_engine::sync::lock(&WRITE);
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
/// it. Each write has its own temp name, so two writers never share one half-written
/// file, and a failed write leaves no temp file behind. It stands in for the app's
/// `write_atomic_json`, which a vendor crate cannot reach.
fn write_map(path: &Path, map: &BTreeMap<String, String>) {
    /// Tells apart the temporary files of the writes this process makes.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let Ok(mut body) = serde_json::to_string_pretty(map) else {
        return;
    };
    body.push('\n');
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = PathBuf::from(tmp);
    if std::fs::write(&tmp, body)
        .and_then(|()| std::fs::rename(&tmp, path))
        .is_err()
    {
        let _ = std::fs::remove_file(&tmp);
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
        // (the `claims.json` idiom), and the rename consumed the per-write temp file.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{{\n  \"{key}\": \"{thread}\"\n}}\n")
        );
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            ["codex-sessions.json"],
            "no per-write temp file is left"
        );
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
    fn a_pathless_store_has_no_conversation_dir_and_nothing_is_created() {
        assert_eq!(
            SessionStore::at(None).conversation_dir("svc/bot/card-42"),
            None
        );
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = store_at(dir.path());
        let conversation = store.conversation_dir("svc/bot/card-42").unwrap();
        assert!(!conversation.exists(), "the call only names the dir");
        assert!(!dir.path().join(ROLLOUTS_DIR).exists());
    }

    #[test]
    fn keys_that_differ_anywhere_get_distinct_conversation_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = store_at(dir.path());
        let keys = [
            "afkd.selfdev/bot/groom-cards/1OW0pvbF#2",
            // Only the service, only the agent, only the key differs.
            "afkd.other/bot/groom-cards/1OW0pvbF#2",
            "afkd.selfdev/デプロイ bot/groom-cards/1OW0pvbF#2",
            "afkd.selfdev/bot/groom-cards/1OW0pvbF#3",
            // A `/`-bearing claim and a unicode one.
            "afkd.selfdev/bot/org/repo#17",
            "afkd.selfdev/bot/グルーミング-17",
            // The same letters split at different `/`s.
            "a/b/c",
            "a/b/c/",
            "a/bc/",
            "ab/c/",
        ];
        let dirs: std::collections::BTreeSet<_> = keys
            .iter()
            .map(|key| store.conversation_dir(key).unwrap())
            .collect();
        assert_eq!(dirs.len(), keys.len(), "no two keys share a dir: {dirs:?}");
    }

    #[test]
    fn a_second_store_over_the_file_names_the_same_conversation_dir() {
        let dir = tempfile::tempdir().unwrap();
        let (first, path) = store_at(dir.path());
        let second = SessionStore::at(Some(path));
        let key = "afkd.selfdev/デプロイ bot/groom-cards/1OW0pvbF#2";
        let conversation = first.conversation_dir(key).unwrap();
        assert_eq!(second.conversation_dir(key), Some(conversation.clone()));
        assert_eq!(
            conversation.parent(),
            Some(dir.path().join(ROLLOUTS_DIR).as_path())
        );
        let leaf = conversation.file_name().unwrap().to_str().unwrap();
        assert_eq!(leaf.len(), 64, "{leaf}");
        assert!(
            leaf.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{leaf}"
        );
    }

    #[test]
    fn two_live_stores_lose_no_entry() {
        // A config reload builds a second store over the file while runs on the first
        // still record: the two must not interleave their writes.
        let dir = tempfile::tempdir().unwrap();
        let (first, path) = store_at(dir.path());
        let second = SessionStore::at(Some(path.clone()));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for i in 0..200 {
                    first.record(&format!("svc/bot/card-a{i}"), &format!("thread-a{i}"));
                }
            });
            scope.spawn(|| {
                for i in 0..200 {
                    second.record(&format!("svc/bot/card-b{i}"), &format!("thread-b{i}"));
                }
            });
        });
        let map = read_map(&path);
        assert_eq!(map.len(), 400, "every entry of both stores is kept");
        for i in 0..200 {
            assert_eq!(
                map.get(&format!("svc/bot/card-a{i}")),
                Some(&format!("thread-a{i}")),
                "the first store's entry {i}"
            );
            assert_eq!(
                map.get(&format!("svc/bot/card-b{i}")),
                Some(&format!("thread-b{i}")),
                "the second store's entry {i}"
            );
        }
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
