//! The engine's deadline must be able to reach a codex child (ADR-0005 decision 3,
//! ADR-0006 OQ1).
//!
//! The worker does not own the per-run timeout: the engine races every
//! `Worker::run` and, on expiry, calls `kill_group(run_token)` on the shared
//! process-group adapter. That only works because the worker spawned through the
//! single chokepoint (`spawn_in_group`), which places the child in a tracked group
//! under the run token. This test drives exactly that, with no engine in the
//! picture: a stub `codex` that would otherwise sleep for ten minutes, and a
//! harness that plays the deadline's part.
//!
//! It is the one leg a unit test cannot fake — a worker that spawned the child
//! directly would build and classify identically and still never be reachable.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use afkd_codex::{CodexWorker, SessionStore, WORKER_KIND};
use afkd_engine::process::ProcessGroups;
use afkd_engine::worker::{RunOutcome, Worker, WorkerTask};
use afkd_system::ChildProcessGroups;

/// A stub standing in for `codex`: it announces its conversation (so the stream is
/// realistic) and then sleeps far past this test's budget, never reaching a terminal
/// turn event. Only a group stop ends it.
const SLEEPY_STUB: &str = r#"#!/bin/sh
printf '%s\n' '{"type":"thread.started","thread_id":"0199a213-81c0-7800-8aa1-bbab2a035a53"}'
sleep 600
"#;

#[test]
fn a_group_stop_reaches_the_workers_child() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stub = dir.path().join("codex-stub.sh");
    std::fs::write(&stub, SLEEPY_STUB).expect("write stub");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    // The adapter is shared between the worker (which spawns into it) and this
    // harness (which plays the engine's deadline) — exactly the production wiring.
    let process_groups = ChildProcessGroups::new();
    let worker = CodexWorker::with_program(
        stub.to_string_lossy().into_owned(),
        std::sync::Arc::clone(&process_groups),
        BTreeMap::new(),
        SessionStore::at(None),
    );
    let task = WorkerTask {
        run_token: "run-dl".into(),
        ..WorkerTask::new("sleeper", WORKER_KIND, "go", dir.path())
    };

    // Run on its own thread: the worker blocks on its reaper, as it does under the
    // engine. A plain `thread::spawn` (not a scope) so a panic in the lane surfaces
    // through the channel timeout instead of hanging a scope's join.
    let (tx, rx) = mpsc::channel();
    let lane = std::thread::spawn(move || {
        let _ = tx.send(worker.run(&task));
    });

    // Play the deadline: the child needs a moment to be forked and registered, so
    // re-issue the stop until the run returns rather than betting on one shot.
    let started = Instant::now();
    let outcome = loop {
        process_groups.kill_group("run-dl");
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(outcome) => break outcome.expect("run does not error"),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                assert!(
                    started.elapsed() < Duration::from_secs(20),
                    "the group stop never reached the child: the worker is still running"
                );
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the worker lane died"),
        }
    };
    lane.join().expect("worker lane panicked");

    // The child was stopped mid-turn, so the stream carries no terminal event: the
    // run classifies `NoReply` (the engine, not the worker, maps its own expiry to
    // `CutShort` — ADR-0006 OQ1).
    assert_eq!(outcome, RunOutcome::no_reply());
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the run ended well inside the 600s the stub would have slept"
    );
}
