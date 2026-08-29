//! Integration coverage of the **`GitlabIssueTrigger` public surface driven over
//! the real `Gitlab` HTTP client** against a crate-local loopback forge — the
//! ADR-0041 parallel to `crates/gitea/tests/forge_lifecycle.rs`. Distinct from the
//! in-src `trigger_issue.rs` `MockClient` tests (which bypass HTTP) and the in-src
//! `client.rs` `Stub` tests (one endpoint each, no trigger logic): here the whole
//! poll → claim (post the `[afkd-claim]` marker, settle, re-read, decide) → status
//! label → run → finish/fail flow runs through the trigger *and* the real REST
//! client *and* the wire.
//!
//! GitLab specifics exercised: the project-id path encoding (`acme%2Fwidgets`),
//! id-based assignment (`assignee_ids`, read-modify-written so a human survives),
//! the single-`PUT` lifecycle (assign / add_labels / remove_labels / state_event all
//! `PUT` the item), `state == "opened"` eligibility, and the **item-scoped**
//! `POST/DELETE …/issues/1/notes[/:id]` the marker rides — GitLab's one genuine
//! divergence from the repo-scoped comment paths at Gitea and GitHub.
//!
//! Every fire is made deterministic by a scripted `Clock` (one `Elapsed` to arm the
//! poll, one for the claim's settle, then `Interrupted`) and a scripted
//! `ScriptRunner`, so there is no timing race.
//!
//! **The stateless-router trap.** The loopback answers every `GET …/issues/1/notes`
//! with one fixed body, so that body must contain our own marker under **the id the
//! `POST` returned** — otherwise `won_claim` cannot find us and every claim here
//! would be lost. A rival marker must likewise be `created_at` within
//! `CLAIM_LIFETIME` *before* ours (an omitted `created_at` decodes as the epoch,
//! i.e. aged out and harmless), so the fixtures spell both stamps.

use std::time::Duration;

use afkd_config::DurationSpec;
use afkd_engine::signal::Signal;
use afkd_engine::sync::StopToken;
use afkd_engine::testutil::{FakeClock, RecordingReporter, ScriptRunner, Tick};
use afkd_engine::trigger::Trigger;
use afkd_forge::testutil::Forge;

use afkd_gitlab::{Gitlab, GitlabConfig, GitlabIssueTrigger, LifecycleAction};

/// One eligible opened issue #1 (source label, no claimed label, unassigned).
const ELIGIBLE: &str = r#"[{"iid":1,"title":"Fix","description":"do it","state":"opened","labels":["afkd::ready"],"assignees":[]}]"#;

/// The single-issue read the assignee verbs make before replacing the set. The claim
/// itself no longer reads or writes the issue at all.
const ISSUE_UNASSIGNED: &str =
    r#"{"iid":1,"title":"Fix","description":"do it","state":"opened","labels":[],"assignees":[]}"#;

/// The id the claim's `POST …/notes` hands back — and so the id the re-read must
/// carry our marker under, and the one the release `DELETE`s.
const CLAIM_ID: u64 = 6744;

/// Our own claim marker, as the `POST` answers it and as it appears in the re-read.
const OUR_MARKER: &str = r#"{"id":6744,"body":"[afkd-claim] owner=bot","author":{"id":7,"username":"bot"},
     "created_at":"2026-07-20T09:06:00Z","updated_at":"2026-07-20T09:06:00Z"}"#;

/// A rival's marker, posted a minute before ours — still well inside
/// `CLAIM_LIFETIME`, so it is live and strictly earlier in the order: we lose.
const RIVAL_MARKER: &str = r#"{"id":6700,"body":"[afkd-claim] owner=other-bot","author":{"id":99,"username":"other-bot"},
     "created_at":"2026-07-20T09:05:00Z","updated_at":"2026-07-20T09:05:00Z"}"#;

/// The encoded single-issue path (`acme/widgets` → `acme%2Fwidgets`).
const ISSUE_PATH: &str = "/api/v4/projects/acme%2Fwidgets/issues/1";
const ISSUES_PATH: &str = "/api/v4/projects/acme%2Fwidgets/issues";
const NOTES_PATH: &str = "/api/v4/projects/acme%2Fwidgets/issues/1/notes";

/// A `GET …/notes` body from the note objects `items`, in order.
fn thread(items: &[&str]) -> String {
    format!("[{}]", items.join(","))
}

/// A forge answering the standard poll→claim script for `issue_list`, with the
/// re-read carrying our marker alone (so the claim is won).
fn forge_with(issue_list: &str) -> Forge {
    forge_with_thread(issue_list, &thread(&[OUR_MARKER]), ISSUE_UNASSIGNED)
}

/// [`forge_with`] over an explicit note thread — the body the claim's re-read decides
/// from — and an explicit single-issue read (what `assign_me`/`unassign` see).
fn forge_with_thread(issue_list: &str, notes: &str, issue: &str) -> Forge {
    Forge::builder()
        .get("/api/v4/user", r#"{"id":7,"username":"bot"}"#)
        .get(ISSUES_PATH, issue_list)
        // Read by `assign_me`/`unassign` only — the claim is a marker now.
        .get(ISSUE_PATH, issue)
        // The claim's marker post; GitLab answers with the created note, and its id
        // is what the claim recognises itself by.
        .route("POST", NOTES_PATH, 201, OUR_MARKER)
        .get(NOTES_PATH, notes)
        // The marker release (lost race, abandon, or run end). Item-scoped, per
        // GitLab's own path shape.
        .route("DELETE", &format!("{NOTES_PATH}/{CLAIM_ID}"), 200, "{}")
        .route("PUT", ISSUE_PATH, 200, "{}")
        .start()
}

fn cfg(
    forge: &Forge,
    on_claim: Vec<LifecycleAction>,
    on_done: Vec<LifecycleAction>,
    on_fail: Vec<LifecycleAction>,
    max_attempts: u32,
) -> GitlabConfig {
    GitlabConfig {
        base_url: forge.base_url().to_string(),
        project: "acme/widgets".into(),
        token: "PAT".into(),
        source_label: "afkd::ready".into(),
        author_me: false,
        max_attempts,
        poll_interval: DurationSpec::Fixed(Duration::from_millis(1)),
        on_claim,
        on_done,
        on_fail,
        follow_comments: None,
    }
}

fn drive(
    forge: &Forge,
    config: &GitlabConfig,
    runner: &ScriptRunner,
    recorder: &std::sync::Arc<RecordingReporter>,
) {
    let tmp = tempfile::tempdir().expect("tmp");
    let client = Gitlab::new(forge.base_url(), config.token.clone());
    let trigger = GitlabIssueTrigger::new(
        Box::new(client),
        config,
        tmp.path().join("work"),
        tmp.path().join("scratch"),
    )
    .with_report(recorder.handle("svc"));
    // Two `Elapsed`s — the poll arms at zero, then the claim settles — and
    // interrupted forever after. The drive loop leaves on the interrupt, so an
    // exhausted `FakeClock::interrupting` ends it deterministically.
    let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed]);
    let stop = StopToken::new();
    trigger.drive(runner, &clock, &stop);
}

#[test]
fn poll_lists_and_claims_an_eligible_issue_over_the_wire() {
    let forge = forge_with(ELIGIBLE);
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert_eq!(runner.seen().len(), 1, "the eligible issue ran once");
    assert!(
        forge.saw("GET", ISSUES_PATH),
        "polled the encoded project path"
    );
    assert!(
        forge.saw_body("POST", "/issues/1/notes", "[afkd-claim] owner=bot"),
        "the claim marker was posted over the wire; captured={:?}",
        forge.captured()
    );
    assert!(
        forge.saw("GET", "/issues/1/notes"),
        "the claim re-read the note log it decides from"
    );
    assert!(
        forge.saw_body("PUT", "/issues/1", r#""add_labels":"afkd::claimed""#),
        "a won claim shows its status label even with no on_claim block"
    );
    // The claim never writes an assignee: with no `on_claim` block nothing PUTs one.
    assert!(
        !forge.saw_body("PUT", "/issues/1", r#""assignee_ids""#),
        "the claim is a marker, not an assignee write; captured={:?}",
        forge.captured()
    );
}

#[test]
fn on_claim_puts_the_assignee_and_the_claimed_label() {
    let forge = forge_with(ELIGIBLE);
    let config = cfg(
        &forge,
        vec![
            LifecycleAction::AssignMe,
            LifecycleAction::LabelAdd("afkd::claimed".into()),
        ],
        vec![],
        vec![],
        1,
    );
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(
        forge.saw_body("PUT", "/issues/1", r#""assignee_ids":[7]"#),
        "on_claim assigned our id (unioned into an empty set); captured={:?}",
        forge.captured()
    );
    assert!(
        forge.saw_body("PUT", "/issues/1", r#""add_labels":"afkd::claimed""#),
        "on_claim added the claimed label"
    );
}

/// An eligible issue that also carries a **human** assignee is
/// claimed and run, and `assign_me` **unions** the bot in rather than replacing the
/// set — under the old replace-set claim the person was evicted, judged a rival, and
/// the issue released on every poll.
#[test]
fn an_issue_a_human_is_assigned_to_is_claimed_and_keeps_its_assignee() {
    let human_assigned = r#"[{"iid":1,"title":"Fix","description":"do it","state":"opened","labels":["afkd::ready"],"assignees":[{"id":42,"username":"robertreviewer"}]}]"#;
    let human_read = r#"{"iid":1,"title":"Fix","description":"do it","state":"opened","labels":[],"assignees":[{"id":42,"username":"robertreviewer"}]}"#;
    let forge = forge_with_thread(human_assigned, &thread(&[OUR_MARKER]), human_read);
    let config = cfg(&forge, vec![LifecycleAction::AssignMe], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert_eq!(
        runner.seen().len(),
        1,
        "a person on the issue is not a rival claimant"
    );
    assert!(
        forge.saw_body("PUT", "/issues/1", r#""assignee_ids":[42,7]"#),
        "the human's row survives the status write; captured={:?}",
        forge.captured()
    );
}

#[test]
fn a_won_claim_runs_the_unit_with_project_number_and_creds_in_env() {
    let forge = forge_with(ELIGIBLE);
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    let ctx = &runner.seen()[0];
    assert_eq!(
        ctx.extra_env.get("GITLAB_PROJECT").map(String::as_str),
        Some("acme/widgets")
    );
    assert_eq!(
        ctx.extra_env.get("GITLAB_ISSUE_NUMBER").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        ctx.extra_env.get("GITLAB_TOKEN").map(String::as_str),
        Some("PAT")
    );
    // The agent-session thread (ADR-0067) is the issue's stable
    // coordinate, not the per-claim journal key.
    assert_eq!(ctx.thread.as_deref(), Some("acme/widgets#1"));
}

#[test]
fn a_clean_run_closes_the_issue_on_done() {
    let forge = forge_with(ELIGIBLE);
    let config = cfg(&forge, vec![], vec![LifecycleAction::Close], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(
        forge.saw_body("PUT", "/issues/1", r#""state_event":"close""#),
        "on_done issued the close state event"
    );
}

#[test]
fn a_faulting_run_removes_the_label_and_unassigns_on_fail() {
    let assigned = r#"{"iid":1,"title":"Fix","description":"do it","state":"opened","labels":[],"assignees":[{"id":7,"username":"bot"}]}"#;
    let forge = forge_with_thread(ELIGIBLE, &thread(&[OUR_MARKER]), assigned);
    let config = cfg(
        &forge,
        vec![],
        vec![],
        vec![
            LifecycleAction::LabelRemove("afkd::claimed".into()),
            LifecycleAction::Unassign,
        ],
        1,
    );
    let runner = ScriptRunner::new([Signal::Fault("boom".into())]);
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(
        forge.saw_body("PUT", "/issues/1", r#""remove_labels":"afkd::claimed""#),
        "on_fail removed the claimed label by name"
    );
    assert!(
        forge.saw_body("PUT", "/issues/1", r#""assignee_ids":[]"#),
        "on_fail took the bot back out (it was the only assignee); captured={:?}",
        forge.captured()
    );
}

#[test]
fn a_lost_claim_race_releases_the_marker_and_runs_nothing() {
    // The re-read carries an earlier, still-live rival marker beside ours, so
    // `won_claim` is false: the trigger deletes its own marker and never runs the
    // unit — and never applies the status label either.
    let forge = forge_with_thread(
        ELIGIBLE,
        &thread(&[RIVAL_MARKER, OUR_MARKER]),
        ISSUE_UNASSIGNED,
    );
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(runner.seen().is_empty(), "a lost race runs nothing");
    // It reached and lost the race: the marker was posted, the log re-read, and then
    // *our* marker (by its own id, on the item's own path) taken back.
    assert!(forge.saw_body("POST", "/issues/1/notes", "[afkd-claim] owner=bot"));
    assert!(forge.saw("GET", "/issues/1/notes"));
    assert!(
        forge.saw("DELETE", &format!("/issues/1/notes/{CLAIM_ID}")),
        "the lost claim released its own marker; captured={:?}",
        forge.captured()
    );
    assert!(
        !forge.saw_body("PUT", "/issues/1", r#""add_labels":"afkd::claimed""#),
        "a lost claim shows no status"
    );
}

/// A won claim's marker is released at **run end** too: the finished unit leaves no
/// marker to out-order the next claim, and the release rides the same item-scoped
/// `DELETE …/issues/1/notes/{id}` the lost path does.
#[test]
fn a_finished_run_releases_its_claim_marker() {
    let forge = forge_with(ELIGIBLE);
    let config = cfg(&forge, vec![], vec![LifecycleAction::Close], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert_eq!(runner.seen().len(), 1, "the unit ran");
    assert!(
        forge.saw("DELETE", &format!("/issues/1/notes/{CLAIM_ID}")),
        "the finished run deleted its marker; captured={:?}",
        forge.captured()
    );
}

#[test]
fn an_already_claimed_issue_is_not_reclaimed() {
    // The eligibility gate over the wire: an issue another afkd already holds carries
    // `afkd::claimed`, so the poll skips it — no marker posted, no fire.
    let claimed = r#"[{"iid":1,"title":"Fix","description":"","state":"opened","labels":["afkd::ready","afkd::claimed"],"assignees":[{"id":99,"username":"someone"}]}]"#;
    let forge = forge_with(claimed);
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(runner.seen().is_empty(), "a claimed issue is skipped");
    assert!(
        !forge.saw("POST", "/issues/1/notes"),
        "never re-claimed; captured={:?}",
        forge.captured()
    );
}

#[test]
fn a_poll_forge_error_is_surfaced_as_a_service_error_not_a_crash() {
    let forge = Forge::builder()
        .get("/api/v4/user", r#"{"id":7,"username":"bot"}"#)
        .route("GET", ISSUES_PATH, 500, "boom")
        .start();
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(runner.seen().is_empty(), "a poll error claims nothing");
    assert!(
        rec.saw("service_error:svc:"),
        "the poll error was surfaced; events={:?}",
        rec.events()
    );
}
