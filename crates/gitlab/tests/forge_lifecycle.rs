//! Integration coverage of the **`GitlabIssueTrigger` public surface driven over
//! the real `Gitlab` HTTP client** against a crate-local loopback forge — the
//! ADR-0041 parallel to `crates/gitea/tests/forge_lifecycle.rs`. Distinct from the
//! in-src `trigger_issue.rs` `MockClient` tests (which bypass HTTP) and the in-src
//! `client.rs` `Stub` tests (one endpoint each, no trigger logic): here the whole
//! poll → claim (id-based assignee + `afkd::claimed` label + race-detecting
//! re-read) → run → finish/fail flow runs through the trigger *and* the real REST
//! client *and* the wire.
//!
//! GitLab specifics exercised: the project-id path encoding (`acme%2Fwidgets`),
//! id-based assignment (`assignee_ids`), the single-`PUT` lifecycle (assign /
//! add_labels / remove_labels / state_event all `PUT` the item), and `state ==
//! "opened"` eligibility.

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

/// The claim re-read that wins: assigned to us (id 7), no rival.
const REREAD_WON: &str = r#"{"iid":1,"title":"Fix","description":"do it","state":"opened","labels":[],"assignees":[{"id":7,"username":"bot"}]}"#;

/// The encoded single-issue path (`acme/widgets` → `acme%2Fwidgets`).
const ISSUE_PATH: &str = "/api/v4/projects/acme%2Fwidgets/issues/1";
const ISSUES_PATH: &str = "/api/v4/projects/acme%2Fwidgets/issues";

fn forge_with(issue_list: &str) -> Forge {
    Forge::builder()
        .get("/api/v4/user", r#"{"id":7,"username":"bot"}"#)
        .get(ISSUES_PATH, issue_list)
        .get(ISSUE_PATH, REREAD_WON)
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
    // One `Elapsed` poll, then interrupted forever — the drive loop leaves on the
    // interrupt, so an exhausted `FakeClock::interrupting` ends it deterministically.
    let clock = FakeClock::interrupting([Tick::Elapsed]);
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
    // The claim assigns by numeric id over a PUT.
    assert!(
        forge.saw_body("PUT", "/issues/1", r#""assignee_ids":[7]"#),
        "claimed by assigning our id"
    );
    assert!(forge.saw("GET", "/issues/1"), "the claim re-read the item");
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
        "on_claim assigned our id"
    );
    assert!(
        forge.saw_body("PUT", "/issues/1", r#""add_labels":"afkd::claimed""#),
        "on_claim added the claimed label"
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
    let forge = forge_with(ELIGIBLE);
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
        "on_fail cleared the assignees"
    );
}

#[test]
fn a_lost_claim_race_releases_and_runs_nothing() {
    let rival = r#"{"iid":1,"title":"Fix","description":"","state":"opened","labels":[],"assignees":[{"id":99,"username":"rival"}]}"#;
    let forge = Forge::builder()
        .get("/api/v4/user", r#"{"id":7,"username":"bot"}"#)
        .get(ISSUES_PATH, ELIGIBLE)
        .get(ISSUE_PATH, rival)
        .route("PUT", ISSUE_PATH, 200, "{}")
        .start();
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(runner.seen().is_empty(), "a lost race runs nothing");
    assert!(
        forge.saw_body("PUT", "/issues/1", r#""remove_labels":"afkd::claimed""#),
        "the lost claim released its label"
    );
    assert!(
        forge.saw_body("PUT", "/issues/1", r#""assignee_ids":[]"#),
        "the lost claim released its assignment"
    );
}

#[test]
fn an_already_claimed_issue_is_not_reclaimed() {
    let claimed = r#"[{"iid":1,"title":"Fix","description":"","state":"opened","labels":["afkd::ready","afkd::claimed"],"assignees":[{"id":99,"username":"someone"}]}]"#;
    let forge = forge_with(claimed);
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(runner.seen().is_empty(), "a claimed issue is skipped");
    assert!(!forge.saw("PUT", "/issues/1"), "never re-claimed");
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
