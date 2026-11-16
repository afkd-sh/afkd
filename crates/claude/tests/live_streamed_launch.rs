//! **Live acceptance** for the streamed launch (`crate::pump`): the real `claude`
//! CLI, driven through the real [`ClaudeWorker`], told something *after* it has
//! already started working.
//!
//! `#[ignore]`d by policy — a live `claude` run is checked by hand, never CI
//! (see the `worker` module docs). Run it deliberately:
//!
//! ```text
//! cargo test -p afkd-claude --test claude_tests live_streamed_launch:: -- --ignored --nocapture
//! ```
//!
//! What it pins is the half no stub can: that the installed CLI really does accept a
//! user message on stdin *while a turn is in flight*, fold it into the same
//! conversation, and exit when the pipe closes. The stub tests beside it prove afkd's
//! plumbing; this proves the protocol afkd's plumbing assumes.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use afkd_claude::ClaudeWorker;
use afkd_engine::inbox::Inbox;
use afkd_engine::log::{CapturedOutput, LogSink};
use afkd_engine::testutil::RecordingSink;
use afkd_engine::worker::{RunOutcome, Worker, WorkerTask};
use afkd_system::ChildProcessGroups;

/// The agent is given a task that takes long enough to still be running when the
/// message lands, and a word to say at the end. The message changes that word. If the
/// run answers with the *new* word, the mid-run delivery reached a turn that had
/// already begun — which is the entire feature.
#[test]
#[ignore = "live claude run: checked by hand, never CI"]
fn a_message_delivered_mid_run_changes_what_the_live_agent_does() {
    let dir = tempfile::TempDir::new().expect("a working dir");
    let queue = Inbox::attached();
    let sink = Arc::new(RecordingSink::new());
    let task = WorkerTask {
        run_token: "live-stream".into(),
        inbox: queue.clone(),
        // Capture the decoded stream so the assertion can read what the agent actually
        // said, not merely that it finished.
        log_capture: Some(CapturedOutput {
            sink: Arc::clone(&sink) as Arc<dyn LogSink>,
            prefix: Arc::from(b"[live] ".as_slice()),
            node: None,
            level: afkd_engine::narrate::NarrationLevel::Every,
        }),
        ..WorkerTask::new(
            "planner",
            "claude",
            "Run `sleep 5` three times, in three separate Bash tool calls, one at a time. \
         Then reply with exactly one word: CHARLIE.",
            dir.path(),
        )
    };

    // Land the message while the first `sleep` is still running.
    let producer = {
        let queue = queue.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(6));
            queue.push("Change of plan: the word to finish with is DELTA, not CHARLIE.");
        })
    };

    let mut configs = BTreeMap::new();
    configs.insert(
        "planner".to_owned(),
        afkd_claude::ClaudeAgentConfig {
            model: Some("haiku".into()),
            permission_mode: Some("bypassPermissions".into()),
            ..Default::default()
        },
    );
    let worker = ClaudeWorker::with_program("claude", ChildProcessGroups::new(), configs);
    let outcome = worker.run(&task).expect("the run does not error");
    producer.join().expect("the producer thread");

    // The run finished rather than hanging — the pipe was closed, so the CLI exited.
    assert!(
        matches!(outcome, RunOutcome::Finished { .. }),
        "a streamed launch reaches a terminal envelope and exits: {outcome:?}"
    );
    // The message was consumed, not left behind.
    assert!(
        queue.drain().is_empty(),
        "the queued message was delivered, not abandoned"
    );

    // And the agent ACTED on it. The run was told to end on CHARLIE and then told,
    // mid-turn, to end on DELTA instead: the transcript carrying DELTA is the proof
    // that a message delivered after the launch reached a turn already in flight.
    let transcript = sink.texts().join("\n");
    assert!(
        transcript.contains("DELTA"),
        "the mid-run message changed what the agent did; transcript:\n{transcript}"
    );
}
