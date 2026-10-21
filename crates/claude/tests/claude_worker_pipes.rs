//! Regression test for the worker's spawn path: a chatty child must never wedge
//! the reaper on a full stderr pipe.
//!
//! The original reaper drained only stdout while stderr was piped but never
//! read. A child that writes more than a pipe buffer (64 KiB) to stderr *before*
//! its stdout result then blocks mid-write, so stdout EOF — and the `wait`
//! behind it — never arrive: the run only ever ends via the deadline cut-short.
//!
//! This test substitutes a stub program (no real `claude`) that dumps well over
//! 128 KiB to stderr and *then* prints a success envelope on stdout, and asserts
//! the worker returns [`RunOutcome::Finished`] promptly — proving both pipes are
//! drained concurrently.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::mpsc;
use std::time::Duration;

use afkd_claude::{ClaudeWorker, WORKER_KIND};
use afkd_engine::worker::{RunOutcome, Worker, WorkerTask};
use afkd_system::ChildProcessGroups;

/// A POSIX-sh stub standing in for `claude`: it floods stderr (~160 KiB, well
/// past the 64 KiB pipe buffer) and only afterwards writes the JSON success
/// envelope to stdout, then exits 0 — exactly the ordering that wedges a worker
/// which fails to drain stderr.
const CHATTY_STUB: &str = r#"#!/bin/sh
i=0
while [ "$i" -lt 2000 ]; do
  echo "diagnostic noise line $i: xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" >&2
  i=$((i + 1))
done
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"DONE"}'
exit 0
"#;

#[test]
fn chatty_stderr_does_not_deadlock_the_worker() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stub = dir.path().join("claude-stub.sh");
    std::fs::write(&stub, CHATTY_STUB).expect("write stub");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    let process_groups = ChildProcessGroups::new();
    // No registered config: the unconfigured "stub" agent runs with default
    // (no-flag) settings — enough to prove both pipes drain to completion.
    let worker = ClaudeWorker::with_program(
        stub.to_string_lossy().into_owned(),
        process_groups,
        BTreeMap::new(),
    );
    let task = WorkerTask {
        run_token: "run-1".into(),
        ..WorkerTask::new("stub", WORKER_KIND, "Reply DONE", dir.path())
    };

    // Run on a thread and bound the wall-clock independently of the agent
    // deadline: if the reaper were wedged this guard catches it instead of
    // hanging the whole suite.
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let outcome = worker.run(&task);
        let _ = tx.send(outcome);
    });
    let outcome = rx
        .recv_timeout(Duration::from_secs(20))
        .expect("worker hung: stderr pipe was not drained")
        .expect("worker run errored");
    handle.join().expect("reaper thread panicked");

    assert!(matches!(outcome, RunOutcome::Finished { .. }));
}
