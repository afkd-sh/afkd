//! Integration coverage of the **`GithubIssueTrigger` public surface driven over
//! the real `Github` HTTP client** against a crate-local loopback forge — the
//! ADR-0041 GitHub parallel. Distinct from the in-src `MockClient` trigger tests
//! (which bypass HTTP) and the in-src `client.rs` `Stub` tests (one endpoint each):
//! here the whole poll → claim (additive assignee + `afkd/claimed` label +
//! race-detecting re-read) → run → finish/fail flow runs through the trigger *and*
//! the real REST client *and* the wire.
//!
//! GitHub specifics exercised: **host → GHES base resolution** — a non-`github.com`
//! host (our `http://127.0.0.1:PORT` loopback) resolves to `…/api/v3`
//! (`github_api_base`), which every captured path carries; additive assignment
//! (`POST …/assignees`) with a `DELETE …/assignees` release; and label add/remove.

use std::time::Duration;

use afkd_config::DurationSpec;
use afkd_engine::signal::Signal;
use afkd_engine::sync::StopToken;
use afkd_engine::testutil::{FakeClock, RecordingReporter, ScriptRunner, Tick};
use afkd_engine::trigger::Trigger;
use afkd_forge::testutil::Forge;

use afkd_github::{Github, GithubConfig, GithubIssueTrigger, LifecycleAction};

/// One eligible open issue #1 (source label, no claimed label, unassigned).
const ELIGIBLE: &str = r#"[{"number":1,"title":"Fix","body":"do it","state":"open","labels":[{"name":"afkd/ready"}],"assignees":[]}]"#;

/// The claim re-read that wins: assigned to us (`bot`), no rival.
const REREAD_WON: &str = r#"{"number":1,"title":"Fix","body":"do it","state":"open","labels":[],"assignees":[{"login":"bot"}]}"#;

// Endpoints hang off the GHES-resolved `…/api/v3` base (the loopback host is not
// github.com, so `github_api_base` treats it as GitHub Enterprise Server).
const ISSUES_PATH: &str = "/api/v3/repos/acme/widgets/issues";
const ISSUE_PATH: &str = "/api/v3/repos/acme/widgets/issues/1";

fn forge_with(issue_list: &str) -> Forge {
    Forge::builder()
        .get("/api/v3/user", r#"{"login":"bot"}"#)
        .get(ISSUES_PATH, issue_list)
        .get(ISSUE_PATH, REREAD_WON)
        .post("/api/v3/repos/acme/widgets/issues/1/assignees", "{}")
        .delete("/api/v3/repos/acme/widgets/issues/1/assignees", "{}")
        .post("/api/v3/repos/acme/widgets/issues/1/labels", "[]")
        .patch(ISSUE_PATH, "{}")
        .default_body("{}")
        .start()
}

fn cfg(
    forge: &Forge,
    on_claim: Vec<LifecycleAction>,
    on_done: Vec<LifecycleAction>,
    on_fail: Vec<LifecycleAction>,
    max_attempts: u32,
) -> GithubConfig {
    GithubConfig {
        host: forge.base_url().to_string(),
        repo: "acme/widgets".into(),
        token: "PAT".into(),
        source_label: "afkd/ready".into(),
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
    config: &GithubConfig,
    runner: &ScriptRunner,
    recorder: &std::sync::Arc<RecordingReporter>,
) {
    let tmp = tempfile::tempdir().expect("tmp");
    // `config.host` is the loopback base; build the client from it (the GHES host
    // resolution to `…/api/v3` happens inside `Github::new`).
    let client = Github::new(forge.base_url(), config.token.clone());
    let trigger = GithubIssueTrigger::new(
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
fn host_resolves_to_the_ghes_api_v3_base_and_claims() {
    let forge = forge_with(ELIGIBLE);
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert_eq!(runner.seen().len(), 1, "the eligible issue ran once");
    // The `/api/v3` prefix on the captured poll proves the GHES host resolution.
    assert!(
        forge.saw("GET", "/api/v3/repos/acme/widgets/issues"),
        "polled under the GHES /api/v3 base"
    );
    assert!(
        forge.saw_body("POST", "/issues/1/assignees", "bot"),
        "claimed by adding the bot as assignee"
    );
    assert!(forge.saw("GET", "/issues/1"), "the claim re-read the issue");
}

#[test]
fn on_claim_adds_the_assignee_and_the_claimed_label() {
    let forge = forge_with(ELIGIBLE);
    let config = cfg(
        &forge,
        vec![
            LifecycleAction::AssignMe,
            LifecycleAction::LabelAdd("afkd/claimed".into()),
        ],
        vec![],
        vec![],
        1,
    );
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(
        forge.saw_body("POST", "/issues/1/assignees", "bot"),
        "on_claim added the bot as assignee"
    );
    assert!(
        forge.saw_body("POST", "/issues/1/labels", "afkd/claimed"),
        "on_claim added the claimed label"
    );
}

#[test]
fn a_won_claim_runs_the_unit_with_repo_number_and_creds_in_env() {
    let forge = forge_with(ELIGIBLE);
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    let ctx = &runner.seen()[0];
    assert_eq!(
        ctx.extra_env.get("GITHUB_REPO").map(String::as_str),
        Some("acme/widgets")
    );
    assert_eq!(
        ctx.extra_env.get("GITHUB_ISSUE_NUMBER").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        ctx.extra_env.get("GITHUB_TOKEN").map(String::as_str),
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
        forge.saw_body("PATCH", "/issues/1", "closed"),
        "on_done PATCHed the state to closed"
    );
}

#[test]
fn a_faulting_run_removes_the_label_and_the_assignee_on_fail() {
    let forge = forge_with(ELIGIBLE);
    let config = cfg(
        &forge,
        vec![],
        vec![],
        vec![
            LifecycleAction::LabelRemove("afkd/claimed".into()),
            LifecycleAction::Unassign,
        ],
        1,
    );
    let runner = ScriptRunner::new([Signal::Fault("boom".into())]);
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(
        forge.saw("DELETE", "/issues/1/labels"),
        "on_fail removed the claimed label by name"
    );
    assert!(
        forge.saw("DELETE", "/issues/1/assignees"),
        "on_fail removed the bot from the assignees"
    );
}

#[test]
fn a_lost_claim_race_releases_and_runs_nothing() {
    let rival = r#"{"number":1,"title":"Fix","body":"","state":"open","labels":[],"assignees":[{"login":"rival"}]}"#;
    let forge = Forge::builder()
        .get("/api/v3/user", r#"{"login":"bot"}"#)
        .get(ISSUES_PATH, ELIGIBLE)
        .get(ISSUE_PATH, rival)
        .default_body("{}")
        .start();
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(runner.seen().is_empty(), "a lost race runs nothing");
    assert!(
        forge.saw("DELETE", "/issues/1/labels"),
        "the lost claim released its label"
    );
    assert!(
        forge.saw("DELETE", "/issues/1/assignees"),
        "the lost claim removed the bot from the assignees"
    );
}

#[test]
fn an_already_claimed_issue_is_not_reclaimed() {
    // The eligibility gate over the wire: an issue another afkd already holds carries
    // `afkd/claimed`, so the poll skips it — no assignee POST, no fire.
    let claimed = r#"[{"number":1,"title":"Fix","body":"","state":"open","labels":[{"name":"afkd/ready"},{"name":"afkd/claimed"}],"assignees":[{"login":"someone"}]}]"#;
    let forge = forge_with(claimed);
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(runner.seen().is_empty(), "a claimed issue is skipped");
    assert!(
        !forge.saw("POST", "/issues/1/assignees"),
        "never re-claimed"
    );
}

#[test]
fn a_poll_forge_error_is_surfaced_as_a_service_error_not_a_crash() {
    let forge = Forge::builder()
        .get("/api/v3/user", r#"{"login":"bot"}"#)
        .route("GET", ISSUES_PATH, 500, "boom")
        .default_body("{}")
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
