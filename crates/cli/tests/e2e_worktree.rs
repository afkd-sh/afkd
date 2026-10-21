//! End-to-end test of `with git.worktree` **isolation** through the real binary
//! (ADR-0015 §3): a `$` line that writes a file behaves completely differently
//! depending solely on whether it is wrapped in `with git.worktree` — inside, the
//! write lands in a throwaway worktree copy under `.afkd/worktrees/<token>/`
//! and is torn down; outside, it lands in the real checkout. A packaged service's run
//! dir, branch and copy are named by its `pkg.name` identity exactly as written.
//!
//! Needs a git repo (so `HEAD` exists for the copy to be cut from); skips loudly
//! when `git` is absent, like the live bwrap test skips without `bwrap`.

mod common;

use std::path::Path;

use common::*;

/// T7 — a write inside `with git.worktree("HEAD")` does not leak into the main
/// checkout, while a sibling write *outside* the block does.
///
/// The guarded `on_run`:
///   - writes `outside.txt` in the service root (the real checkout),
///   - writes `leaked.txt` inside `with git.worktree("HEAD") { … }` (the copy),
///   - touches the `done.marker` sentinel last.
///
/// Because the marker is only reached after the worktree block returns, its
/// presence proves the copy was created, the body ran, and teardown completed
/// without faulting. We then assert the isolation boundary:
///   - `outside.txt` IS present in the main checkout,
///   - `leaked.txt` is NOT — it only ever existed inside the (now-removed) copy.
#[test]
fn git_worktree_writes_do_not_leak_into_the_main_checkout() {
    if !git_available() {
        eprintln!("SKIP e2e_worktree: `git` not found on PATH (the deterministic afkd-engine git.worktree unit tests remain the proof).");
        return;
    }

    let dir = dir_with_config(
        r#"import "core"; import "core:git"; import "core:interval"

worker :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      $ echo outside > outside.txt
      with git.worktree("HEAD") {
        $ echo leaked > leaked.txt
      }
      $ touch done.marker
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
        "the write inside `with git.worktree` stayed in the throwaway copy and was torn down"
    );
}

/// A packaged service's run dir and worktree branch are its `pkg.name` identity exactly as
/// written, through the real daemon: `develop` in package `lunchbox` writes its scratch under
/// `runs/lunchbox.develop/<token>`, cuts `afkd/run/lunchbox.develop/<token>`, and checks the
/// copy out at `.afkd/worktrees/lunchbox.develop/<token>` — one token across all three.
///
/// The body records each from inside the run (the scratch dir the run was handed, and the
/// branch and directory `git` itself reports inside the worktree copy), so nothing here is
/// re-derived through `name_segment`: the expected spellings are literal.
#[test]
fn a_packaged_services_run_dir_and_branch_are_its_identity() {
    if !git_available() {
        eprintln!("SKIP e2e_worktree: `git` not found on PATH (the deterministic afkd-system worktree unit tests remain the proof).");
        return;
    }

    let home = tempfile::TempDir::new().expect("tempdir");
    let out = home.path().display();
    let package = format!(
        r##"develop :: service(interval) {{
  every 100ms

  on_run(run: core.Run) {{
    if sh("test ! -f done.marker").ok {{
      $ printf '%s\n' #{{run.scratch_dir}} > {out}/scratch.txt
      with git.worktree("HEAD") {{
        $ git rev-parse --abbrev-ref HEAD > {out}/branch.txt
        $ pwd -P > {out}/worktree.txt
      }}
      $ touch done.marker
    }}
  }}
}}
"##
    );
    let dir = dir_with_tree("", &[("lunchbox", &package)]);
    git_init_repo(dir.path());

    let run = run_observing(dir.path(), DONE);
    assert_eq!(
        run.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&run.stderr)
    );

    let scratch = read_trimmed(home.path(), "scratch.txt");
    let token = scratch
        .rsplit_once('/')
        .map(|(_, leaf)| leaf.to_string())
        .expect("the scratch dir has a leaf");
    assert!(
        !token.is_empty() && !token.contains('/'),
        "the run token is one segment: {token:?}"
    );

    let runs = runs_root(dir.path());
    assert_eq!(
        scratch,
        runs.join("lunchbox.develop")
            .join(&token)
            .display()
            .to_string(),
        "the run dir is the identity as written"
    );
    assert!(
        Path::new(&scratch).is_dir(),
        "the run dir persists: {scratch}"
    );
    let services: Vec<String> = std::fs::read_dir(&runs)
        .expect("read the run corpus")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        services,
        vec!["lunchbox.develop".to_string()],
        "the corpus holds the one service dir"
    );

    assert_eq!(
        read_trimmed(home.path(), "branch.txt"),
        format!("afkd/run/lunchbox.develop/{token}"),
        "git reports the branch under the identity as written"
    );
    let repo = dir.path().canonicalize().expect("canonical repo");
    assert_eq!(
        read_trimmed(home.path(), "worktree.txt"),
        repo.join(".afkd/worktrees/lunchbox.develop")
            .join(&token)
            .display()
            .to_string(),
        "the copy is checked out under the identity as written"
    );
}
