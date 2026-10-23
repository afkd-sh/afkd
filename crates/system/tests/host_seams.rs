//! The system-level integration suite: exercise the real OS adapters through the
//! crate's **public** paths against `tempfile` scratch dirs — real effects, but
//! hermetic (no network, no creds, no shared host state). Each test owns its own
//! throwaway directory.
//!
//! Only the seams with no inline equivalent live here: the real file watcher's
//! coarse event kinds (including the atomic rename-over-temp save, ADR-0016 §9) and
//! the worktree isolation property. The filesystem/exit-code/working-dir/extra-env
//! adapters are proven inline beside their production code, against the same real
//! files and real spawns.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use afkd_engine::context::RunToken;
use afkd_engine::fswatch::{EventKind, FsWatch, PathEvent, WatchOutcome};
use afkd_engine::sync::StopToken;
use afkd_engine::worktree::Worktrees;

use afkd_system::fswatch::SystemFsWatch;
use afkd_system::subprocess::ChildProcessGroups;
use afkd_system::worktree::GitWorktrees;

/// The drain's ordering barrier: a file created in the watched directory **after**
/// the operation under test. inotify delivers one watch's events in order, so
/// seeing this one proves every earlier event has already been delivered — the
/// drain stops on it with no sleep, no window count, and no timeout.
const SENTINEL: &str = "zzz-drain-sentinel";

/// Watch `dir`, run `op`, and return **every** coarse [`PathEvent`] the real
/// watcher reported for it, draining up to the sentinel.
///
/// Returning the whole set (rather than a bool from a bounded poll) is what lets
/// each case below assert the *kind* it is named for and print what actually
/// arrived when it does not — an adapter that mapped every OS event to `Create`
/// would fail the modify/delete/rename cases here, and pass a path-only check.
///
/// No sleep arms the watcher first: `SystemFsWatch::new` returns only once the OS
/// watch is registered (`notify`'s `watch()` waits for its event loop's reply), so
/// a write issued after construction cannot be missed.
fn events_during(dir: &std::path::Path, op: impl FnOnce()) -> Vec<PathEvent> {
    let source = SystemFsWatch::new(&[dir.to_path_buf()]).unwrap();
    let stop = StopToken::new();
    op();
    let seen = drain_to_sentinel(&source, &stop, &dir.join(SENTINEL), || {});
    stop.stop();
    seen
}

/// Write `sentinel` (which must be **in scope** for `source`, or this blocks forever)
/// after running `op`, and return every event drained up to it — asserting on the way
/// that no returned batch is empty.
fn drain_to_sentinel(
    source: &SystemFsWatch,
    stop: &StopToken,
    sentinel: &std::path::Path,
    op: impl FnOnce(),
) -> Vec<PathEvent> {
    op();
    std::fs::write(sentinel, b"").unwrap();
    let mut seen = Vec::new();
    while let WatchOutcome::Events(batch) = source.next_events(stop) {
        assert!(!batch.is_empty(), "a returned batch is never empty");
        let last = batch.iter().any(|e| e.path == sentinel);
        seen.extend(batch);
        if last {
            break;
        }
    }
    seen
}

/// Whether `events` carries a `kind` event for the file called `name`.
fn saw(events: &[PathEvent], name: &str, kind: EventKind) -> bool {
    events
        .iter()
        .any(|e| e.path.ends_with(name) && e.kind == kind)
}

/// The real fs watcher surfaces each change under a watched root as its own kind: a
/// create as `Create`, and a rewrite and a removal of a file seeded before the watcher
/// arms as `Modify` and `Delete` — not as a create. The names are deliberately not
/// boring ASCII tokens: a watched tree holds whatever the user's editor writes.
#[test]
fn system_fswatch_observes_each_real_change_as_its_kind() {
    // (file name, seeded before the watcher arms, the change, the kind it surfaces as).
    type Case = (&'static str, bool, fn(&std::path::Path), EventKind);
    let cases: [Case; 3] = [
        (
            "ändrad fil 😀.txt",
            false,
            |file| std::fs::write(file, b"hi").unwrap(),
            EventKind::Create,
        ),
        (
            "tracked.txt",
            true,
            |file| std::fs::write(file, b"rewritten").unwrap(),
            EventKind::Modify,
        ),
        (
            "doomed — 消す.txt",
            true,
            |file| std::fs::remove_file(file).unwrap(),
            EventKind::Delete,
        ),
    ];
    for (name, seeded, op, kind) in cases {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(name);
        if seeded {
            std::fs::write(&file, b"initial").unwrap();
        }
        let events = events_during(dir.path(), || op(&file));
        assert!(saw(&events, name, kind), "{kind:?} of {name}: {events:?}");
    }
}

/// ADR-0016 §9 through the **real** OS: an editor's atomic save — write a temp
/// beside the target, then `rename` it over the target — must surface as a
/// `Modify` of the target, so a `watch … events modify` service still runs. The
/// normalization is unit-tested against synthetic `notify` events; this is the only
/// place it is driven against what inotify actually reports (a `Both` event, or a
/// separate `From`/`To` pair, depending on how the kernel coalesces the move).
#[test]
fn system_fswatch_surfaces_an_atomic_rename_save_as_a_modify() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("save.txt");
    std::fs::write(&target, b"before").unwrap();
    let temp = dir.path().join("save.txt.tmp");

    let events = events_during(dir.path(), || {
        std::fs::write(&temp, "after — sparad 😀").unwrap();
        std::fs::rename(&temp, &target).unwrap();
    });
    assert!(
        saw(&events, "save.txt", EventKind::Modify),
        "a rename over the watched target surfaces as a modify, not a create: {events:?}"
    );
    // ...and the vanished temp reads as a delete, so a `modify`-only filter
    // ignores it rather than running twice on one save.
    assert!(
        saw(&events, "save.txt.tmp", EventKind::Delete),
        "the temp that was renamed away surfaces as a delete: {events:?}"
    );
}

/// A `paths` entry naming a file inside a directory that is **also** watched must add
/// no second OS watch — and crucially must not downgrade the directory's recursion.
/// `notify`'s recursive watch registers every existing sub-directory with
/// `is_recursive = true`, and that flag is what it consults to watch a **newly created**
/// one; re-watching any of those paths non-recursively re-inserts it with the flag off,
/// and the new sub-tree is silently lost. This is the only thing that would catch that
/// regression, so it is driven against the real kernel.
///
/// The file root is **nested** (`<dir>/djup/älg.md`), not a direct child: its parent is
/// a sub-directory the recursive walk already registered, which is exactly the entry a
/// careless plan would downgrade. A directory created *after* arming, one level below
/// it, must still deliver its contents.
///
/// The nested write is **re-issued**: `notify` adds a new sub-directory's watch from its
/// own event loop, so a write racing that is legitimately lost, and re-issuing replaces
/// it rather than waiting out a guessed window. Each round is bounded by a fresh
/// in-scope sentinel in the watched directory itself.
#[test]
fn system_fswatch_keeps_recursion_when_a_file_inside_the_root_is_also_a_root() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("djup 😀");
    std::fs::create_dir(&sub).unwrap();
    let nested_root = sub.join("älg.md");
    std::fs::write(&nested_root, "# Läs mig 😀\n").unwrap();

    let source = SystemFsWatch::new(&[dir.path().to_path_buf(), nested_root.clone()]).unwrap();
    let stop = StopToken::new();
    // Created AFTER arming, under the sub-directory the file root sits in: only a watch
    // still flagged recursive picks it up.
    let deeper = sub.join("ännu djupare");
    std::fs::create_dir(&deeper).unwrap();

    let mut saw_deeper = false;
    for round in 0..40 {
        let sentinel = dir.path().join(format!("{SENTINEL}-{round}"));
        let seen = drain_to_sentinel(&source, &stop, &sentinel, || {
            std::fs::write(deeper.join("gran.md"), b"# deeper").unwrap();
        });
        saw_deeper = seen.iter().any(|e| e.path.ends_with("gran.md"));
        if saw_deeper {
            break;
        }
    }
    stop.stop();
    assert!(
        saw_deeper,
        "a file root inside the watched dir must not downgrade its recursive watch"
    );
}

/// A `paths` entry naming a file is watched through its parent directory, which
/// necessarily sees that file's **siblings** — nothing asked for those, so they must
/// not reach the engine. inotify delivers one watch's events in order, so touching the
/// file root *after* writing the sibling makes the assertion exact: a leaked sibling
/// would necessarily arrive first.
#[test]
fn system_fswatch_does_not_wake_a_file_root_on_its_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let watched = dir.path().join("a.txt");
    std::fs::write(&watched, b"a").unwrap();

    let source = SystemFsWatch::new(std::slice::from_ref(&watched)).unwrap();
    let stop = StopToken::new();
    let sibling = dir.path().join("bilaga — 😀.txt");
    // The file root itself is the in-scope sentinel: nothing else in this directory is.
    let seen = drain_to_sentinel(&source, &stop, &watched, || {
        std::fs::write(&sibling, b"not yours").unwrap();
    });
    stop.stop();

    assert!(
        !seen.iter().any(|e| e.path == sibling),
        "a sibling of a file root must not reach the engine: {seen:?}"
    );
    assert!(
        seen.iter().any(|e| e.path == watched),
        "the file root's own change must reach the engine: {seen:?}"
    );
}

/// A write inside a created git worktree does **not** leak into the main checkout:
/// the copy is a separate working tree, so a new file in it is invisible to the
/// original repo path (the isolation the `in_worktree` step relies on).
///
/// `git` is invoked unconditionally: it is present on the baseline host, and
/// `worktree.rs`'s own tests already require it, so the `which`-style skip this
/// file used to carry only ever silently greened a host with a broken `git`.
#[test]
fn git_worktree_write_does_not_leak_into_the_main_checkout() {
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "it@it"]);
    git(&["config", "user.name", "it"]);
    std::fs::write(repo.path().join("seed.txt"), "seed").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-qm", "seed"]);

    let wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new());
    let token = RunToken::new("iso123");
    let wt = wts.create("main", &token).expect("create worktree");

    // A file created inside the copy must not appear in the main checkout.
    std::fs::write(wt.path().join("only-in-copy.txt"), "copy").unwrap();
    assert!(
        wt.path().join("only-in-copy.txt").exists(),
        "the write lands in the copy"
    );
    assert!(
        !repo.path().join("only-in-copy.txt").exists(),
        "the copy write did not leak into the main checkout"
    );

    wts.teardown(wt);
}
