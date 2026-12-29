//! Session resume/cold-start (ADR-0067), driven end-to-end through the REAL
//! `CodexWorker`, a PATH-stub `codex` that echoes the argv it saw, and a real
//! on-disk session store. No real CLI is invoked.
//!
//! Codex mints its own conversation ids and has no `--session-id`, so — unlike
//! claude, which *tells* the CLI a derived id — afkd remembers the id it saw in
//! `~/.local/state/afkd/codex-sessions.json`. Four behaviours are pinned:
//!
//! 1. **cold then resume** — the first run records the `thread.started` id, and a
//!    second run of the same service+agent+key (through a *freshly built* store, as
//!    a config reload or a daemon restart would) spawns `exec --json … resume <that id>
//!    -- <prompt>`: the subcommand follows every option of `exec`.
//! 2. **pruned conversation** — a resume whose rollout is gone starts no conversation
//!    at all and prints codex's `no rollout found for thread id` to stderr; the worker
//!    detects the miss by that marker, respawns once cold, finishes, and re-records the
//!    *new* id. A resume merely stopped before it replies is no miss.
//! 3. **no session key** — never resumes, and never writes the map at all.
//! 4. **across scratch dirs** — a run's codex home is thrown away with its scratch, so the
//!    rollouts a conversation needs live in the store's `codex-rollouts`, one dir per
//!    conversation, and a later run under a fresh scratch finds the earlier run's.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use afkd_codex::{CodexAgentConfig, CodexWorker, SessionStore, WORKER_KIND};
use afkd_engine::process::ProcessGroups;
use afkd_engine::worker::{RunOutcome, Worker, WorkerError, WorkerTask};
use afkd_system::ChildProcessGroups;

/// The documented terminal event a successful stub prints — the same literal the
/// crate's unit tests classify `Finished`.
const TURN_COMPLETED: &str = r#"{"type":"turn.completed","usage":{"input_tokens":24763,"cached_input_tokens":24448,"output_tokens":122,"reasoning_output_tokens":0}}"#;

/// The agent's final message, a completed `agent_message` item: multi-line and unicode,
/// in the documented item shape.
const AGENT_MESSAGE: &str = r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"yes\n\nsafe to ship — renames `ünï` ✓"}}"#;

/// The conversation id a cold run reports, in the vendor's uuid v7 shape.
const COLD_ID: &str = "0199a213-81c0-7800-8aa1-bbab2a035a53";

/// A *different* id, minted by the cold respawn after a pruned-rollout miss.
const FRESH_ID: &str = "0199b7c4-2f10-7a01-9d33-1c0de5b1a4f9";

/// Writes `body` to a temp `#!/bin/sh` stub, marks it `0o755`, and returns it with its
/// owning `TempDir` (kept alive so the script survives the call).
fn shell_stub(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let script = dir.path().join("codex-stub.sh");
    std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).expect("write stub");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    (dir, script)
}

/// Runs `worker` on `task`, retrying past a transient `ETXTBSY` launch race, an error
/// holding `Text file busy` (a freshly-`chmod`'d stub can see the file busy under parallel
/// tests; the real `codex` never does); any other error panics.
/// An `ETXTBSY` spawn fails before exec, so it writes no argv line — the log stays clean
/// across retries.
fn run_until_finished(worker: &CodexWorker, task: &WorkerTask) -> RunOutcome {
    for _ in 0..50 {
        // Bound the wall-clock per attempt so a wedged reaper fails loud, not hangs.
        let result = std::thread::scope(|s| {
            let (tx, rx) = mpsc::channel();
            s.spawn(move || {
                let _ = tx.send(worker.run(task));
            });
            rx.recv_timeout(Duration::from_secs(20))
                .expect("worker hung")
        });
        match result {
            Ok(outcome) => return outcome,
            Err(err) if err.to_string().contains("Text file busy") => {}
            Err(err) => panic!("run failed: {err}"),
        }
    }
    worker.run(task).expect("run does not error")
}

/// Reads the argv log the stub appends to, one invocation per line (args
/// space-separated).
fn argv_lines(log: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// A worker over `stub`, whose one agent (`bot`) carries `session`, remembering
/// conversations in the store at `store_path`.
fn worker_with(
    stub: &std::path::Path,
    session: Option<&str>,
    store_path: &std::path::Path,
) -> CodexWorker {
    worker_in(ChildProcessGroups::new(), stub, session, store_path)
}

/// [`worker_with`] spawning into `process_groups`, which the caller keeps to stop a run.
fn worker_in(
    process_groups: Arc<ChildProcessGroups>,
    stub: &std::path::Path,
    session: Option<&str>,
    store_path: &std::path::Path,
) -> CodexWorker {
    let mut configs = BTreeMap::new();
    configs.insert(
        "bot".to_owned(),
        CodexAgentConfig {
            session: session.map(str::to_owned),
            ..Default::default()
        },
    );
    CodexWorker::with_program(
        stub.to_string_lossy().into_owned(),
        process_groups,
        configs,
        SessionStore::at(Some(store_path.to_path_buf())),
    )
}

fn session_task(dir: &std::path::Path) -> WorkerTask {
    WorkerTask {
        run_token: "run-session".into(),
        service_name: Some("svc".into()),
        claim: Some("card-42".into()),
        ..WorkerTask::new("bot", WORKER_KIND, "go", dir)
    }
}

/// The recorded thread id for `key` in the store file at `path`.
fn recorded(path: &std::path::Path, key: &str) -> Option<String> {
    let body = std::fs::read_to_string(path).ok()?;
    let map: BTreeMap<String, String> = serde_json::from_str(&body).ok()?;
    map.get(key).cloned()
}

#[test]
fn a_second_run_resumes_the_first_runs_conversation() {
    // Run 1 is cold (nothing remembered): its argv carries no `resume`, and the
    // `thread.started` id it reported is recorded under `<service>/<agent>/<key>`.
    // Run 2 runs through a FRESHLY BUILT worker over the same store file — what a
    // config reload or a daemon restart builds — and resumes that id positionally.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let log = dir.path().join("argv.log");
    let store = dir.path().join("codex-sessions.json");
    let (_stub_dir, stub) = shell_stub(&format!(
        "echo \"$@\" >> '{}'\nprintf '%s\\n' '{{\"type\":\"thread.started\",\"thread_id\":\"{COLD_ID}\"}}' '{AGENT_MESSAGE}' '{TURN_COMPLETED}'",
        log.display()
    ));
    let task = session_task(dir.path());

    // Each run reports the conversation it ran in and the agent's last message: what
    // a `reply` reads as `session` and `text`.
    let finished_in = |outcome: RunOutcome| match outcome {
        RunOutcome::Finished {
            text,
            session,
            turns,
            ..
        } => {
            assert_eq!(text, "yes\n\nsafe to ship — renames `ünï` ✓");
            assert_eq!(turns, Some(1), "one exec is one turn");
            session
        }
        other => panic!("expected Finished, got {other:?}"),
    };
    let cold = worker_with(&stub, Some("@{run:thread}"), &store);
    assert_eq!(
        finished_in(run_until_finished(&cold, &task)).as_deref(),
        Some(COLD_ID),
        "the cold run finished in the conversation it started"
    );
    assert_eq!(
        recorded(&store, "svc/bot/card-42").as_deref(),
        Some(COLD_ID),
        "the conversation id was remembered under the resolved key"
    );
    assert!(
        !argv_lines(&log)
            .last()
            .expect("one invocation")
            .contains(" resume "),
        "a cold run never resumes: {:?}",
        argv_lines(&log)
    );

    let reloaded = worker_with(&stub, Some("@{run:thread}"), &store);
    assert_eq!(
        finished_in(run_until_finished(&reloaded, &task)).as_deref(),
        Some(COLD_ID),
        "the resuming run finished in the conversation it continued"
    );
    let last = argv_lines(&log)
        .last()
        .cloned()
        .expect("a second invocation");
    assert!(
        last.starts_with("exec --json") && last.ends_with(&format!(" resume {COLD_ID} -- go")),
        "the second run continues the first run's conversation: {last}"
    );
}

#[test]
fn a_pruned_conversation_cold_starts_and_re_records() {
    // The rollout behind a remembered id is gone, so codex starts no conversation on
    // the resume leg: it prints its `no rollout found for thread id` error to stderr and
    // exits 1. The worker detects the miss by that marker, respawns once cold — where
    // the stub mints a DIFFERENT id and completes its turn — and records the new id over
    // the stale one.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let log = dir.path().join("argv.log");
    let store = dir.path().join("codex-sessions.json");
    std::fs::write(&store, "{\n  \"svc/bot/card-42\": \"stale-pruned-id\"\n}\n").expect("seed");

    let body = format!(
        r#"echo "$@" >> '{log}'
for a in "$@"; do
  case "$a" in
    resume)
      echo 'Error: thread/resume: no rollout found for thread id stale-pruned-id' >&2
      exit 1 ;;
  esac
done
printf '%s\n' '{{"type":"thread.started","thread_id":"{FRESH_ID}"}}' '{TURN_COMPLETED}'"#,
        log = log.display(),
    );
    let (_stub_dir, stub) = shell_stub(&body);
    let worker = worker_with(&stub, Some("@{run:thread}"), &store);

    assert!(
        matches!(
            run_until_finished(&worker, &session_task(dir.path())),
            RunOutcome::Finished { session: Some(id), .. } if id == FRESH_ID
        ),
        "the cold respawn finished in the conversation it minted"
    );

    let lines = argv_lines(&log);
    let resume_at = lines
        .iter()
        .position(|l| l.starts_with("exec --json") && l.ends_with(" resume stale-pruned-id -- go"))
        .expect("the stale id was tried first");
    let cold_at = lines
        .iter()
        .position(|l| l.starts_with("exec --json") && !l.contains(" resume "))
        .expect("a cold respawn followed");
    assert!(
        resume_at < cold_at,
        "resume precedes the respawn: {lines:?}"
    );
    assert_eq!(
        recorded(&store, "svc/bot/card-42").as_deref(),
        Some(FRESH_ID),
        "the new conversation replaced the pruned one"
    );
}

#[test]
fn an_agent_with_no_session_key_never_resumes_and_writes_nothing() {
    // The default: every run is its own conversation. Nothing is looked up, nothing
    // is recorded — the map file is never even created.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let log = dir.path().join("argv.log");
    let store = dir.path().join("codex-sessions.json");
    let (_stub_dir, stub) = shell_stub(&format!(
        "echo \"$@\" >> '{}'\nprintf '%s\\n' '{{\"type\":\"thread.started\",\"thread_id\":\"{COLD_ID}\"}}' '{TURN_COMPLETED}'",
        log.display()
    ));
    let worker = worker_with(&stub, None, &store);

    // codex started a conversation, but nothing will continue it: no session.
    assert!(matches!(
        run_until_finished(&worker, &session_task(dir.path())),
        RunOutcome::Finished { session: None, .. }
    ));
    assert!(
        !argv_lines(&log).iter().any(|l| l.contains("resume")),
        "no session key ⇒ no resume: {:?}",
        argv_lines(&log)
    );
    assert!(
        !store.exists(),
        "a keyless agent writes no session map at all"
    );
}

#[test]
fn a_second_run_finds_the_first_runs_rollout_across_scratch_dirs() {
    // The stub finds rollouts the way the CLI does: a cold run mints `thread-N` and writes
    // `$CODEX_HOME/sessions/…/rollout-…-thread-N.jsonl`; `resume <id>` looks for that file
    // under `$CODEX_HOME/sessions` (following links) and fails with codex's own error on a
    // miss. Each run has a scratch of its own, so only a rollout kept outside it is found.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let counter = dir.path().join("counter");
    let log = dir.path().join("argv.log");
    let store = dir.path().join("state/codex-sessions.json");
    let body = format!(
        r#"echo "$@" >> '{log}'
report() {{
  printf '%s\n' "{{\"type\":\"thread.started\",\"thread_id\":\"$1\"}}" '{AGENT_MESSAGE}' '{TURN_COMPLETED}'
}}
id=
prev=
for a in "$@"; do
  if [ "$prev" = resume ]; then id=$a; fi
  prev=$a
done
if [ -n "$id" ]; then
  if find -L "$CODEX_HOME/sessions" -name "rollout-*-$id.jsonl" 2>/dev/null | grep -q .; then
    report "$id"
  else
    echo "Error: thread/resume: no rollout found for thread id $id" >&2
    exit 1
  fi
else
  n=$(cat '{counter}' 2>/dev/null || echo 0)
  n=$((n + 1))
  echo "$n" > '{counter}'
  mkdir -p "$CODEX_HOME/sessions/2026/12/17"
  : > "$CODEX_HOME/sessions/2026/12/17/rollout-2026-12-17T00-00-00-thread-$n.jsonl"
  report "thread-$n"
fi"#,
        log = log.display(),
        counter = counter.display(),
    );
    let (_stub_dir, stub) = shell_stub(&body);

    // A worker built afresh for each run, with agents `bot` and `other` on one session key.
    let build = || {
        let configs = ["bot", "other"].map(|name| {
            (
                name.to_owned(),
                CodexAgentConfig {
                    session: Some("@{run:thread}".to_owned()),
                    ..Default::default()
                },
            )
        });
        CodexWorker::with_program(
            stub.to_string_lossy().into_owned(),
            ChildProcessGroups::new(),
            BTreeMap::from(configs),
            SessionStore::at(Some(store.clone())),
        )
    };
    // One run of `agent` in a scratch dir of its own, dropped when the run is done.
    let run_in_fresh_scratch = |agent: &str| {
        let scratch = tempfile::TempDir::new().expect("scratch");
        let task = WorkerTask {
            scratch_dir: Some(scratch.path().join("run")),
            ..WorkerTask {
                run_token: "run-rollouts".into(),
                service_name: Some("svc".into()),
                claim: Some("card-42".into()),
                ..WorkerTask::new(agent, WORKER_KIND, "go", dir.path())
            }
        };
        match run_until_finished(&build(), &task) {
            RunOutcome::Finished { session, .. } => session,
            other => panic!("expected Finished, got {other:?}"),
        }
    };

    assert_eq!(run_in_fresh_scratch("bot").as_deref(), Some("thread-1"));
    assert_eq!(
        run_in_fresh_scratch("bot").as_deref(),
        Some("thread-1"),
        "the second run found the first run's rollout and continued it: {:?}",
        argv_lines(&log)
    );
    assert_eq!(
        recorded(&store, "svc/bot/card-42").as_deref(),
        Some("thread-1")
    );
    assert_eq!(
        std::fs::read_to_string(&counter)
            .expect("the counter")
            .trim(),
        "1",
        "only the first run started a conversation"
    );

    // Another agent is another conversation: a fresh id, and a dir of its own.
    assert_eq!(run_in_fresh_scratch("other").as_deref(), Some("thread-2"));
    let reader = SessionStore::at(Some(store.clone()));
    let dirs: Vec<_> = ["svc/bot/card-42", "svc/other/card-42"]
        .map(|key| reader.conversation_dir(key).expect("a store path"))
        .into();
    assert_ne!(dirs[0], dirs[1]);
    for (dir, id) in dirs.iter().zip(["thread-1", "thread-2"]) {
        assert_eq!(
            dir.parent(),
            Some(store.with_file_name(afkd_codex::ROLLOUTS_DIR).as_path())
        );
        let rollout = dir.join(format!("2026/12/17/rollout-2026-12-17T00-00-00-{id}.jsonl"));
        assert!(rollout.is_file(), "{}", rollout.display());
    }
}

/// A multi-line unicode prompt of about 200 KiB, too long to be one argument.
fn long_prompt() -> String {
    "レビューして ✓ \"quoted\" \\ back\n\n".repeat(5_000)
}

/// A stub that logs its argv to `log`, reads stdin to its end into `read` when its argv
/// ends in `-`, and then completes a turn in [`FRESH_ID`]. With `pruned`, a `resume` reads
/// stdin the same way and then misses as codex does, so `read` gets every spawn's input.
fn stdin_stub(
    log: &std::path::Path,
    read: &std::path::Path,
    pruned: bool,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let miss = if pruned {
        r#"case " $* " in
  *" resume "*) echo 'Error: thread/resume: no rollout found for thread id stale-pruned-id' >&2; exit 1 ;;
esac"#
    } else {
        ""
    };
    shell_stub(&format!(
        r#"echo "$@" >> '{log}'
for last in "$@"; do :; done
[ "$last" = - ] && cat >> '{read}'
{miss}
printf '%s\n' '{{"type":"thread.started","thread_id":"{FRESH_ID}"}}' '{AGENT_MESSAGE}' '{TURN_COMPLETED}'"#,
        log = log.display(),
        read = read.display(),
    ))
}

#[test]
fn a_long_prompt_goes_over_stdin() {
    // Too long for one argument, the prompt is replaced by `-` and written to stdin, which
    // is then closed: the stub answers only at the end of its input.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let log = dir.path().join("argv.log");
    let read = dir.path().join("stdin");
    let store = dir.path().join("codex-sessions.json");
    let (_stub_dir, stub) = stdin_stub(&log, &read, false);
    let prompt = long_prompt();
    assert!(prompt.len() > 128 * 1024);
    let task = WorkerTask {
        prompt: prompt.clone(),
        ..session_task(dir.path())
    };

    let outcome = run_until_finished(&worker_with(&stub, None, &store), &task);

    assert!(
        matches!(&outcome, RunOutcome::Finished { text, .. } if text == "yes\n\nsafe to ship — renames `ünï` ✓"),
        "{outcome:?}"
    );
    let lines = argv_lines(&log);
    assert!(lines.len() == 1 && lines[0].ends_with(" -- -"), "{lines:?}");
    assert_eq!(std::fs::read_to_string(&read).expect("stdin"), prompt);
}

#[test]
fn a_pruned_conversation_gets_a_long_prompt_on_both_spawns() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let log = dir.path().join("argv.log");
    let read = dir.path().join("stdin");
    let store = dir.path().join("codex-sessions.json");
    std::fs::write(&store, "{\n  \"svc/bot/card-42\": \"stale-pruned-id\"\n}\n").expect("seed");
    let (_stub_dir, stub) = stdin_stub(&log, &read, true);
    let prompt = long_prompt();
    let task = WorkerTask {
        prompt: prompt.clone(),
        ..session_task(dir.path())
    };

    let worker = worker_with(&stub, Some("@{run:thread}"), &store);
    let outcome = run_until_finished(&worker, &task);

    assert!(
        matches!(&outcome, RunOutcome::Finished { session: Some(id), .. } if id == FRESH_ID),
        "{outcome:?}"
    );
    let lines = argv_lines(&log);
    let [resumed, cold] = &lines[..] else {
        panic!("a resume and a respawn: {lines:?}");
    };
    assert!(
        resumed.ends_with(" resume stale-pruned-id -- -"),
        "{lines:?}"
    );
    assert!(
        cold.ends_with(" -- -") && !cold.contains(" resume "),
        "{lines:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&read).expect("stdin"),
        prompt.repeat(2)
    );
}

#[test]
fn a_missing_program_fails_the_run_with_the_systems_words() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let store = dir.path().join("codex-sessions.json");
    let worker = worker_with(&dir.path().join("no-such-codex"), None, &store);
    let Err(err) = worker.run(&session_task(dir.path())) else {
        panic!("the launch is refused");
    };
    assert!(
        err.to_string()
            .starts_with("could not launch codex: No such file or directory"),
        "{err}"
    );
}

/// Runs `worker` on `task` on its own thread and plays the engine's deadline: the stop
/// is re-issued until the run returns, since the child needs a moment to be registered.
/// Returns what the run returned, so the caller can retry a launch that failed.
fn run_until_stopped(
    process_groups: &ChildProcessGroups,
    worker: CodexWorker,
    task: WorkerTask,
) -> Result<RunOutcome, WorkerError> {
    let token = task.run_token.clone();
    let (tx, rx) = mpsc::channel();
    let lane = std::thread::spawn(move || {
        let _ = tx.send(worker.run(&task));
    });
    let started = Instant::now();
    let outcome = loop {
        process_groups.kill_group(&token);
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(outcome) => break outcome,
            Err(mpsc::RecvTimeoutError::Timeout) => assert!(
                started.elapsed() < Duration::from_secs(20),
                "the group stop never reached the child: the worker is still running"
            ),
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the worker lane died"),
        }
    };
    lane.join().expect("worker lane panicked");
    outcome
}

#[test]
fn a_stopped_resume_is_not_respawned() {
    // A stop that lands while the resume leg runs is no pruned conversation: the run ends
    // `NoReply`, spawns nothing cold (which no stop would bound), and leaves the live id.
    // It is also the test that the engine's deadline reaches the child, which holds only
    // because the worker spawns through the tracked process group.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let log = dir.path().join("argv.log");
    let store = dir.path().join("codex-sessions.json");
    std::fs::write(&store, "{\n  \"svc/bot/card-42\": \"live-id\"\n}\n").expect("seed");

    let body = format!(
        r#"echo "$@" >> '{log}'
for a in "$@"; do
  case "$a" in
    resume) sleep 600 ;;
  esac
done
printf '%s\n' '{{"type":"thread.started","thread_id":"{FRESH_ID}"}}' '{TURN_COMPLETED}'"#,
        log = log.display(),
    );
    let (_stub_dir, stub) = shell_stub(&body);
    let process_groups = ChildProcessGroups::new();

    // A launch that hit `ETXTBSY` wrote no argv, so retry the whole run.
    let mut outcome = RunOutcome::finished();
    for _ in 0..50 {
        let worker = worker_in(
            Arc::clone(&process_groups),
            &stub,
            Some("@{run:thread}"),
            &store,
        );
        match run_until_stopped(&process_groups, worker, session_task(dir.path())) {
            Ok(stopped) => outcome = stopped,
            Err(err) if err.to_string().contains("Text file busy") => continue,
            Err(err) => panic!("run failed: {err}"),
        }
        if !argv_lines(&log).is_empty() {
            break;
        }
    }

    let lines = argv_lines(&log);
    assert_eq!(
        outcome,
        RunOutcome::no_reply(),
        "a stopped resume has no reply"
    );
    assert_eq!(lines.len(), 1, "one spawn, no respawn: {lines:?}");
    assert!(
        lines[0].starts_with("exec --json") && lines[0].ends_with(" resume live-id -- go"),
        "the one spawn resumes the live conversation: {lines:?}"
    );
    assert!(
        !lines.iter().any(|l| !l.contains(" resume ")),
        "no cold respawn: {lines:?}"
    );
    assert_eq!(
        recorded(&store, "svc/bot/card-42").as_deref(),
        Some("live-id"),
        "the live id is left alone"
    );
}
