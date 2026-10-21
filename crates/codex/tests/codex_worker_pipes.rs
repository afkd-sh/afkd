//! Regression test for the worker's spawn path: a chatty child must never wedge
//! the reaper on a full stderr pipe.
//!
//! A reaper that drained only stdout while stderr was piped but never read would
//! hang here: a child that writes more than a pipe buffer (64 KiB) to stderr
//! *before* its stdout events then blocks mid-write, so stdout EOF — and the
//! `wait` behind it — never arrive, and the run only ever ends via the deadline
//! cut-short. Codex under `--json` narrates plenty on stderr, so this is not a
//! hypothetical shape.
//!
//! The stub (no real `codex`) dumps well over 128 KiB to stderr and *then* prints
//! the terminal turn event on stdout; the worker must return
//! [`RunOutcome::Finished`] promptly — proving both pipes are drained concurrently.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::mpsc;
use std::time::Duration;

use afkd_codex::{CodexWorker, SessionStore, WORKER_KIND};
use afkd_engine::worker::{RunOutcome, Worker, WorkerTask};
use afkd_system::ChildProcessGroups;

/// A POSIX-sh stub standing in for `codex`: it floods stderr (~160 KiB, well
/// past the 64 KiB pipe buffer) and only afterwards writes the documented
/// `turn.completed` event to stdout, then exits 0 — exactly the ordering that
/// wedges a worker which fails to drain stderr.
const CHATTY_STUB: &str = r#"#!/bin/sh
i=0
while [ "$i" -lt 2000 ]; do
  echo "diagnostic noise line $i: xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" >&2
  i=$((i + 1))
done
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":24763,"cached_input_tokens":24448,"output_tokens":122,"reasoning_output_tokens":0}}'
exit 0
"#;

#[test]
fn chatty_stderr_does_not_deadlock_the_worker() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stub = dir.path().join("codex-stub.sh");
    std::fs::write(&stub, CHATTY_STUB).expect("write stub");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    // No registered config: the unconfigured "stub" agent runs with default
    // (no-flag) settings — enough to prove both pipes drain to completion. The
    // pathless store never resumes and never writes.
    let worker = CodexWorker::with_program(
        stub.to_string_lossy().into_owned(),
        ChildProcessGroups::new(),
        BTreeMap::new(),
        SessionStore::at(None),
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
