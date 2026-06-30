//! The first system-level integration suite (the `crates/system/tests/` dir held
//! no `.rs` before this): exercise the real OS adapters end-to-end against
//! `tempfile` scratch dirs — real effects, but hermetic (no network, no creds, no
//! shared host state). Each test owns its own throwaway directory.
//!
//! Anything that needs the `git` binary is gated behind a `which`-style skip so a
//! minimal host without git stays green (a skip prints a note and passes — never a
//! flaky red).

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::time::Duration;

use afkd_engine::command::CommandRunner;
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::filesystem::FileSystem;
use afkd_engine::fswatch::{FsWatch, WatchOutcome};
use afkd_engine::sync::StopToken;
use afkd_engine::worktree::Worktrees;

use afkd_system::command::ShellCommandRunner;
use afkd_system::fs::RealFileSystem;
use afkd_system::fswatch::SystemFsWatch;
use afkd_system::prefix::LinePrefix;
use afkd_system::subprocess::ChildProcessGroups;
use afkd_system::worktree::GitWorktrees;

/// Is a usable `git` on PATH? Used to skip the worktree case on a minimal host.
fn git_available() -> bool {
    std::process::Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn ctx_in(dir: &tempfile::TempDir) -> RunContext {
    RunContext::new(
        dir.path(),
        dir.path().join("scratch"),
        RunToken::new("run-it"),
    )
}

#[test]
fn real_filesystem_create_read_delete_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let fs = RealFileSystem::new();

    let nested = dir.path().join("a/b/c");
    fs.create_dir_all(&nested).unwrap();
    assert!(fs.exists(&nested), "create_dir_all built the nested tree");

    let file = nested.join("note.txt");
    std::fs::write(&file, "hello").unwrap();
    assert!(fs.exists(&file));
    assert_eq!(fs.read(&file).unwrap(), "hello");

    fs.delete(&file).unwrap();
    assert!(!fs.exists(&file), "delete removed the leaf");
    // Reading a now-absent file is an error, not a panic.
    assert!(fs.read(&file).is_err());
}

#[test]
fn shell_command_runner_maps_exit_codes() {
    // A trivial true/false through the real spawn chokepoint asserts the exit-status
    // mapping end-to-end (no sandbox, so it spawns unchanged).
    let dir = tempfile::tempdir().unwrap();
    let runner = ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("it"));
    assert!(runner.run("true", &ctx_in(&dir)).succeeded());
    assert!(!runner.run("false", &ctx_in(&dir)).succeeded());
}

#[test]
fn system_fswatch_observes_a_real_create_within_a_bounded_window() {
    let dir = tempfile::tempdir().unwrap();
    let source = SystemFsWatch::new(&[dir.path().to_path_buf()]).unwrap();
    let stop = StopToken::new();
    // Give the watcher a beat to arm, then create a file under the root.
    std::thread::sleep(Duration::from_millis(50));
    std::fs::write(dir.path().join("touched.txt"), b"hi").unwrap();

    // Poll a bounded number of short windows for the event to surface, then drop.
    let mut saw = false;
    for _ in 0..40 {
        match source.next_events(&stop) {
            WatchOutcome::Events(batch) => {
                if batch.iter().any(|e| e.path.ends_with("touched.txt")) {
                    saw = true;
                    break;
                }
            }
            WatchOutcome::Interrupted => break,
        }
    }
    stop.stop();
    assert!(
        saw,
        "the real watcher surfaces a create under a watched root"
    );
}

#[test]
fn git_worktree_create_and_teardown() {
    if !git_available() {
        eprintln!("skipping git_worktree_create_and_teardown: no `git` on PATH");
        return;
    }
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
    let token = RunToken::new("it123");
    let wt = wts.create("main", &token).expect("create worktree");
    assert!(wt.path().exists(), "the copy dir exists");
    assert!(
        wt.path().join("seed.txt").exists(),
        "the copy has the commit"
    );

    // Teardown is best-effort and force-removes the copy.
    let path = wt.path().to_path_buf();
    wts.teardown(wt);
    assert!(!path.exists(), "teardown removed the copy dir");
}
