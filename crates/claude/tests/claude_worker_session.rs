//! Session resume/cold-start (ADR-0067), driven end-to-end through the REAL
//! `ClaudeWorker` and a PATH-stub `claude` that echoes the argv it saw (the
//! `path-stub-claude-worker` hermetic pattern). No real CLI is invoked.
//!
//! Three behaviours are pinned:
//!
//! 1. **resume→cold fallback** — a stub that fails a `--resume` with the not-found
//!    marker (a spawn *success* that classifies `NoReply`) is respawned once under the
//!    same id in `--session-id` create mode, yielding `Finished` — proving the miss
//!    detection, the respawn, and the stable id across both.
//! 2. **session values** — a task sent on a v2 session value (lang-v2 §9.5) carries its
//!    key, which an agent with no `session` setting folds into the id as a setting key
//!    is: its first send mints the conversation, a later one resumes it, another key is
//!    another conversation, and each outcome names the id that round-tripped through
//!    the flags.
//! 3. **cold runs** — no setting, or a claimless `@{run:thread}` key, names no
//!    conversation.
//! 4. **made agents** — a task carrying an agent a local's call made as its code ran
//!    (lang-v2 §9.1) launches with that agent's model, not the one built for its name.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use afkd_claude::session::session_id;
use afkd_claude::{ClaudeAgentConfig, ClaudeWorker, WORKER_KIND};
use afkd_engine::worker::{RunOutcome, Worker, WorkerTask};
use afkd_lang::{Agent, SettingsEntry, SettingsTree, SettingsValue};
use afkd_system::ChildProcessGroups;

/// The terminal `result` envelope a stub prints on a successful spawn — the same
/// literal the lib tests classify `Finished`.
const SUCCESS_ENVELOPE: &str =
    r#"{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":1}"#;

/// Writes `body` to a temp `#!/bin/sh` stub, marks it `0o755`, and returns it with its
/// owning `TempDir` (kept alive so the script survives the call).
fn shell_stub(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let script = dir.path().join("claude-stub.sh");
    std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).expect("write stub");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    (dir, script)
}

/// Runs `worker` on `task`, retrying past a transient `ETXTBSY` launch race (a
/// freshly-`chmod`'d stub can see the file busy under parallel tests; the real
/// `claude` never does). An `ETXTBSY` spawn fails before exec, so it writes no argv
/// line — the log stays clean across retries.
fn run_until_finished(worker: &ClaudeWorker, task: &WorkerTask) -> RunOutcome {
    for _ in 0..50 {
        // Bound the wall-clock per attempt so a wedged reaper fails loud, not hangs.
        let outcome = std::thread::scope(|s| {
            let (tx, rx) = mpsc::channel();
            s.spawn(move || {
                let _ = tx.send(worker.run(task).expect("run does not error"));
            });
            rx.recv_timeout(Duration::from_secs(20))
                .expect("worker hung")
        });
        if outcome != RunOutcome::no_reply() {
            return outcome;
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

/// The token following `flag` on an argv line, or `None`.
fn value_after<'a>(line: &'a str, flag: &str) -> Option<&'a str> {
    let mut toks = line.split_whitespace();
    while let Some(tok) = toks.next() {
        if tok == flag {
            return toks.next();
        }
    }
    None
}

fn worker_with(stub: &std::path::Path, session: &str) -> ClaudeWorker {
    let mut configs = BTreeMap::new();
    configs.insert(
        "bot".to_owned(),
        ClaudeAgentConfig {
            session: Some(session.to_owned()),
            ..Default::default()
        },
    );
    ClaudeWorker::with_program(
        stub.to_string_lossy().into_owned(),
        ChildProcessGroups::new(),
        configs,
    )
}

fn session_task(dir: &std::path::Path) -> WorkerTask {
    WorkerTask {
        run_token: "run-session".into(),
        service_name: Some("svc".into()),
        ..WorkerTask::new("bot", WORKER_KIND, "go", dir)
    }
}

#[test]
fn a_resume_miss_respawns_cold_under_the_same_id() {
    // The stub fails a `--resume` with the not-found marker (no envelope, non-zero) and
    // succeeds a `--session-id` mint. The worker tries resume, detects the miss, and
    // respawns once in create mode under the SAME id — yielding `Finished`.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let log = dir.path().join("argv.log");
    let body = format!(
        r#"echo "$@" >> '{log}'
for a in "$@"; do
  case "$a" in
    --resume) echo 'No conversation found with session ID: x' >&2; exit 1 ;;
    --session-id) printf '%s\n' '{SUCCESS_ENVELOPE}'; exit 0 ;;
  esac
done
exit 0"#,
        log = log.display(),
    );
    let (_stub_dir, stub) = shell_stub(&body);
    let worker = worker_with(&stub, "@{run:thread}");
    let task = WorkerTask {
        claim: Some("card-42".into()),
        ..session_task(dir.path())
    };

    let outcome = run_until_finished(&worker, &task);
    assert!(
        matches!(outcome, RunOutcome::Finished { .. }),
        "the cold respawn finished: {outcome:?}"
    );

    let expected = session_id(Some("svc"), "bot", "card-42");
    // The respawn created the conversation under the id the resume tried.
    assert!(
        matches!(&outcome, RunOutcome::Finished { session: Some(id), .. } if *id == expected),
        "{outcome:?}"
    );
    let lines = argv_lines(&log);
    // A resume invocation THEN a create invocation, both carrying the same stable id.
    let resume_at = lines
        .iter()
        .position(|l| value_after(l, "--resume") == Some(expected.as_str()))
        .expect("a --resume with the derived id");
    let create_at = lines
        .iter()
        .position(|l| value_after(l, "--session-id") == Some(expected.as_str()))
        .expect("a --session-id with the same id");
    assert!(
        resume_at < create_at,
        "resume precedes the cold respawn: {lines:?}"
    );
    // The mint carries the human-readable name (the resolved claim key).
    assert_eq!(
        value_after(&lines[create_at], "-n"),
        Some("card-42"),
        "the mint labels the session with the resolved key: {lines:?}"
    );
}

#[test]
fn a_cold_run_reports_no_session() {
    // No `session` setting, and a `@{run:thread}` key on a claimless run: both are cold
    // starts, so neither outcome names a conversation, though both carry the message.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let (_stub_dir, stub) = shell_stub(&format!("printf '%s\\n' '{SUCCESS_ENVELOPE}'\nexit 0"));
    let bare = ClaudeWorker::with_program(
        stub.to_string_lossy().into_owned(),
        ChildProcessGroups::new(),
        BTreeMap::new(),
    );
    let claimless = worker_with(&stub, "@{run:thread}");
    for worker in [&bare, &claimless] {
        let outcome = run_until_finished(worker, &session_task(dir.path()));
        assert!(
            matches!(&outcome, RunOutcome::Finished { session: None, text, .. } if text == "done"),
            "{outcome:?}"
        );
    }
}

#[test]
fn a_session_values_key_resumes_through_the_flags() {
    // A stub that remembers the ids it minted: `--session-id X` mints X, and `--resume X`
    // hits only a minted X, else misses with the marker, as the real CLI does.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let log = dir.path().join("argv.log");
    let minted = dir.path().join("minted");
    let body = format!(
        r#"echo "$@" >> '{log}'
known=$(cat '{minted}' 2>/dev/null)
prev=''
for a in "$@"; do
  case "$prev" in
    --resume)
      case "
$known
" in
        *"
$a
"*) printf '%s\n' '{SUCCESS_ENVELOPE}'; exit 0 ;;
      esac
      echo 'No conversation found with session ID: x' >&2; exit 1 ;;
    --session-id) echo "$a" >> '{minted}'; printf '%s\n' '{SUCCESS_ENVELOPE}'; exit 0 ;;
  esac
  prev="$a"
done
printf '%s\n' '{SUCCESS_ENVELOPE}'
exit 0"#,
        log = log.display(),
        minted = minted.display(),
    );
    let (_stub_dir, stub) = shell_stub(&body);
    // No `session` setting: the session value alone keys the conversation.
    let worker = ClaudeWorker::with_program(
        stub.to_string_lossy().into_owned(),
        ChildProcessGroups::new(),
        BTreeMap::new(),
    );
    let sent_on = |run: &str, key: &str| WorkerTask {
        run_token: run.into(),
        service_name: Some("svc".into()),
        session: Some(key.into()),
        ..WorkerTask::new("bot", WORKER_KIND, "go", dir.path())
    };
    let chat = session_id(Some("svc"), "bot", "run1/session-1");
    let notes = session_id(Some("svc"), "bot", "notes — メモ ✓");
    // Each outcome names the conversation it ran in — a v2 `reply`'s `session`.
    for (task, id) in [
        (sent_on("run1", "run1/session-1"), &chat),
        (sent_on("run1", "run1/session-1"), &chat),
        (sent_on("run1", "notes — メモ ✓"), &notes),
        (sent_on("run2", "notes — メモ ✓"), &notes),
    ] {
        let outcome = run_until_finished(&worker, &task);
        assert!(
            matches!(&outcome, RunOutcome::Finished { session: Some(s), .. } if s == id),
            "{outcome:?}"
        );
    }
    let lines = argv_lines(&log);
    let flags: Vec<(&str, &str)> = lines
        .iter()
        .map(|line| match value_after(line, "--resume") {
            Some(id) => ("--resume", id),
            None => (
                "--session-id",
                value_after(line, "--session-id").unwrap_or(""),
            ),
        })
        .collect();
    assert_eq!(
        flags,
        [
            ("--resume", chat.as_str()),
            ("--session-id", chat.as_str()),
            ("--resume", chat.as_str()),
            ("--resume", notes.as_str()),
            ("--session-id", notes.as_str()),
            ("--resume", notes.as_str()),
        ],
        "{lines:?}"
    );
    // The mint is labelled with the key.
    assert_eq!(value_after(&lines[1], "-n"), Some("run1/session-1"));
}

#[test]
fn a_made_agent_launches_with_its_own_model() {
    // The worker was built with `pick::writer` at model `opus`, the agent the load knew;
    // the code made it with `claude-sonnet-5` when it ran, which the task carries.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let log = dir.path().join("argv.log");
    let body = format!(
        r#"echo "$@" >> '{log}'
printf '%s\n' '{SUCCESS_ENVELOPE}'"#,
        log = log.display(),
    );
    let (_stub_dir, stub) = shell_stub(&body);
    let configs = BTreeMap::from([(
        "pick::writer".to_owned(),
        ClaudeAgentConfig {
            model: Some("opus".into()),
            ..Default::default()
        },
    )]);
    let worker = ClaudeWorker::with_program(
        stub.to_string_lossy().into_owned(),
        ChildProcessGroups::new(),
        configs,
    );
    let made = Agent {
        name: "pick::writer".into(),
        namespace: "pick".into(),
        line: 4,
        file: dir.path().join("daemon.afkd"),
        worker_kind: WORKER_KIND.into(),
        timeout: Duration::from_secs(300),
        skills: Vec::new(),
        settings: SettingsTree::from_entries(vec![SettingsEntry {
            key: "model".into(),
            line: 4,
            value: Some(SettingsValue::Scalar("claude-sonnet-5".into())),
            block: None,
        }]),
        plugin_settings: Vec::new(),
        reply: None,
        tools: Vec::new(),
        declared: None,
    };
    let task = WorkerTask {
        run_token: "run-made".into(),
        ..WorkerTask::new(
            "pick::writer",
            WORKER_KIND,
            "write one line — 一行 ✓",
            dir.path(),
        )
    };
    let made_task = WorkerTask {
        made: Some(Arc::new(made)),
        ..task.clone()
    };
    for task in [&made_task, &task] {
        let outcome = run_until_finished(&worker, task);
        assert!(
            matches!(outcome, RunOutcome::Finished { .. }),
            "{outcome:?}"
        );
    }
    let lines = argv_lines(&log);
    assert_eq!(lines.len(), 2, "one launch per task: {lines:?}");
    assert_eq!(value_after(&lines[0], "--model"), Some("claude-sonnet-5"));
    assert_eq!(value_after(&lines[1], "--model"), Some("opus"));
}
