//! End-to-end test of `in_worktree` **isolation** through the real binary
//! (ADR-0015 §3): a `run_cmd` that writes a file behaves completely differently
//! depending solely on whether it is wrapped in `in_worktree` — inside, the
//! write lands in a throwaway worktree copy under `.afkd/worktrees/<token>/`
//! and is torn down; outside, it lands in the real checkout.
//!
//! Needs a git repo (so `HEAD` exists for the copy to be cut from); skips loudly
//! when `git` is absent, like the live bwrap test skips without `bwrap`.

mod common;

use common::*;

/// T7 — a write inside `in_worktree HEAD` does not leak into the main checkout,
/// while a sibling write *outside* the block does.
///
/// The guarded `on_trigger`:
///   - writes `outside.txt` in the service root (the real checkout),
///   - writes `leaked.txt` inside `in_worktree HEAD { … }` (the copy),
///   - touches the `done.marker` sentinel last.
///
/// Because the marker is only reached after the worktree block returns, its
/// presence proves the copy was created, the body ran, and teardown completed
/// without faulting. We then assert the isolation boundary:
///   - `outside.txt` IS present in the main checkout,
///   - `leaked.txt` is NOT — it only ever existed inside the (now-removed) copy.
#[test]
fn in_worktree_writes_do_not_leak_into_the_main_checkout() {
    if !git_available() {
        eprintln!("SKIP e2e_worktree: `git` not found on PATH (the deterministic afkd-engine in_worktree unit tests remain the proof).");
        return;
    }

    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo outside > outside.txt"
              in_worktree HEAD {
                run_cmd "echo leaked > leaked.txt"
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );
    git_init_repo(dir.path());

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "outside.txt"),
        "outside",
        "the write outside the worktree lands in the real checkout"
    );
    assert!(
        !dir.path().join("leaked.txt").exists(),
        "the write inside `in_worktree` stayed in the throwaway copy and was torn down"
    );
}
