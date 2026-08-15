//! Integration coverage of the **`GiteaIssueTrigger` public surface driven over
//! the real `Gitea` HTTP client** against a crate-local loopback forge
//! (`afkd_forge::testutil::Forge`). This is distinct from the two existing in-src suites: the
//! `trigger_issue.rs` `#[cfg(test)] mod tests` drives a `MockClient` that bypasses
//! HTTP entirely, and `client.rs`'s `http_tests` pin one endpoint each without any
//! trigger logic. Here the **whole** poll → claim (assign + label + race-detecting
//! re-read) → run → finish/fail flow runs through the trigger *and* the real REST
//! client *and* the wire — the client↔trigger contract neither of the others
//! exercises.
//!
//! Every fire is made deterministic by a scripted `Clock` (one `Elapsed` poll then
//! `Interrupted`) and a scripted `StepsRunner`, so there is no timing race: the
//! forge answers a fixed script and the captured requests are asserted after
//! `drive` returns (its `thread::scope` joins the unit thread first).

use std::time::Duration;

use afkd_config::DurationSpec;
use afkd_engine::signal::Signal;
use afkd_engine::sync::StopToken;
use afkd_engine::testutil::{FakeClock, RecordingReporter, ScriptRunner, Tick};
use afkd_engine::trigger::Trigger;
use afkd_forge::testutil::Forge;

use afkd_gitea::{DiscussWith, Gitea, GiteaConfig, GiteaIssueTrigger, LifecycleAction};

/// One eligible open issue #1 (source label, no claimed label, unassigned).
const ELIGIBLE: &str = r#"[{"number":1,"title":"Fix","body":"do it","state":"open","labels":[{"id":9,"name":"afkd/ready"}],"assignees":[]}]"#;

/// The claim re-read that wins: issue assigned to us (`bot`), no rival.
const REREAD_WON: &str = r#"{"number":1,"title":"Fix","body":"do it","state":"open","assignees":[{"login":"bot"}],"labels":[]}"#;

/// A forge answering the standard poll→claim script for `issue_list`, with the
/// re-read winning the claim (assigned to `bot`).
fn forge_with(issue_list: &str) -> Forge {
    Forge::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .get("/api/v1/repos/acme/widgets/issues", issue_list)
        .get("/api/v1/repos/acme/widgets/issues/1", REREAD_WON)
        .get(
            "/api/v1/repos/acme/widgets/labels",
            r#"[{"id":1,"name":"afkd/claimed"}]"#,
        )
        .patch("/api/v1/repos/acme/widgets/issues/1", REREAD_WON)
        .post("/api/v1/repos/acme/widgets/issues/1/labels", "[]")
        .delete("/api/v1/repos/acme/widgets/issues/1/labels/1", "{}")
        .start()
}

/// A config for a single-repo gitea trigger against `forge`, with the given
/// lifecycle actions and `max_attempts`.
fn cfg(
    forge: &Forge,
    on_claim: Vec<LifecycleAction>,
    on_done: Vec<LifecycleAction>,
    on_fail: Vec<LifecycleAction>,
    max_attempts: u32,
) -> GiteaConfig {
    GiteaConfig {
        base_url: forge.base_url().to_string(),
        repo: "acme/widgets".into(),
        org: String::new(),
        token: "PAT".into(),
        source_label: "afkd/ready".into(),
        author_me: false,
        max_attempts,
        poll_interval: DurationSpec::Fixed(Duration::from_millis(1)),
        on_claim,
        on_done,
        on_fail,
        on_needs_input: Vec::new(),
        discuss_with: None,
    }
}

/// Build a trigger over the real `Gitea` client pointed at `forge`, routing its
/// diagnostics into `recorder`, and drive it for exactly one poll with `runner`.
fn drive(
    forge: &Forge,
    config: &GiteaConfig,
    runner: &ScriptRunner,
    recorder: &std::sync::Arc<RecordingReporter>,
) {
    let tmp = tempfile::tempdir().expect("tmp");
    let client = Gitea::new(forge.base_url(), config.token.clone());
    let trigger = GiteaIssueTrigger::new(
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

    assert_eq!(
        runner.seen().len(),
        1,
        "the eligible issue ran exactly once"
    );
    assert!(
        forge.saw("GET", "/repos/acme/widgets/issues"),
        "polled for issues"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/1", "bot"),
        "claimed by assigning the bot over the wire"
    );
    assert!(
        forge.saw("GET", "/repos/acme/widgets/issues/1"),
        "the claim re-read hit the single-issue endpoint"
    );
}

#[test]
fn on_claim_posts_the_assignee_and_the_claimed_label() {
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
        forge.saw_body("PATCH", "/issues/1", "bot"),
        "on_claim assigned the bot"
    );
    assert!(
        forge.saw_body("POST", "/issues/1/labels", "afkd/claimed"),
        "on_claim posted the claimed label"
    );
}

#[test]
fn a_won_claim_runs_the_unit_with_repo_and_number_and_creds_in_env() {
    let forge = forge_with(ELIGIBLE);
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    let ctx = &runner.seen()[0];
    assert_eq!(
        ctx.extra_env.get("GITEA_REPO").map(String::as_str),
        Some("acme/widgets")
    );
    assert_eq!(
        ctx.extra_env.get("GITEA_ISSUE_NUMBER").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        ctx.extra_env.get("GITEA_TOKEN").map(String::as_str),
        Some("PAT")
    );
    assert!(ctx.extra_env.contains_key("GITEA_BASE_URL"));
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
fn a_faulting_run_unassigns_and_removes_the_label_on_fail() {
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

    // The label is resolved to its id then removed by id (never the all-clearing path).
    assert!(
        forge.saw("DELETE", "/issues/1/labels/1"),
        "on_fail removed the claimed label by id"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/1", r#""assignees":[]"#),
        "on_fail cleared the assignees"
    );
}

#[test]
fn a_lost_claim_race_releases_and_runs_nothing() {
    // The re-read shows a rival assignee, so `won_claim` is false: the trigger
    // releases (remove-by-id + unassign) and never runs the unit.
    let rival = r#"{"number":1,"title":"Fix","body":"do it","state":"open","assignees":[{"login":"rival"}],"labels":[]}"#;
    let forge = Forge::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .get("/api/v1/repos/acme/widgets/issues", ELIGIBLE)
        .get("/api/v1/repos/acme/widgets/issues/1", rival)
        .get(
            "/api/v1/repos/acme/widgets/labels",
            r#"[{"id":1,"name":"afkd/claimed"}]"#,
        )
        .patch("/api/v1/repos/acme/widgets/issues/1", rival)
        .post("/api/v1/repos/acme/widgets/issues/1/labels", "[]")
        .delete("/api/v1/repos/acme/widgets/issues/1/labels/1", "{}")
        .start();
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(runner.seen().is_empty(), "a lost race runs nothing");
    assert!(
        forge.saw("DELETE", "/issues/1/labels/1"),
        "the lost claim's label was released by id"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/1", r#""assignees":[]"#),
        "the lost claim's assignment was released"
    );
}

#[test]
fn an_already_claimed_issue_is_not_reclaimed() {
    let claimed = r#"[{"number":1,"title":"Fix","body":"","state":"open","labels":[{"id":9,"name":"afkd/ready"},{"id":1,"name":"afkd/claimed"}],"assignees":[{"login":"someone"}]}]"#;
    let forge = forge_with(claimed);
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(runner.seen().is_empty(), "a claimed issue is skipped");
    assert!(
        !forge.saw("PATCH", "/issues/1"),
        "a claimed issue is never re-claimed"
    );
}

#[test]
fn a_closed_issue_is_not_eligible() {
    let closed = r#"[{"number":1,"title":"Fix","body":"","state":"closed","labels":[{"id":9,"name":"afkd/ready"}],"assignees":[]}]"#;
    let forge = forge_with(closed);
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(runner.seen().is_empty(), "a closed issue is not claimed");
}

#[test]
fn an_empty_poll_is_a_clean_no_fire() {
    let forge = forge_with("[]");
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(runner.seen().is_empty(), "an empty poll runs nothing");
    assert!(
        forge.saw("GET", "/repos/acme/widgets/issues"),
        "still polled"
    );
    assert!(!rec.saw("service_error:"), "an empty poll is not an error");
}

#[test]
fn a_poll_forge_error_is_surfaced_as_a_service_error_not_a_crash() {
    let forge = Forge::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        // The issues list answers 500: the poll error must be swallowed + reported.
        .route("GET", "/api/v1/repos/acme/widgets/issues", 500, "boom")
        .start();
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(runner.seen().is_empty(), "a poll error claims nothing");
    assert!(
        rec.saw("service_error:svc:"),
        "the poll error was surfaced as a non-fire service_error; events={:?}",
        rec.events()
    );
}

#[test]
fn org_wide_polling_lists_repos_then_claims() {
    let forge = Forge::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .get(
            "/api/v1/orgs/acme/repos",
            r#"[{"full_name":"acme/widgets"}]"#,
        )
        .get("/api/v1/repos/acme/widgets/issues", ELIGIBLE)
        .get("/api/v1/repos/acme/widgets/issues/1", REREAD_WON)
        .get(
            "/api/v1/repos/acme/widgets/labels",
            r#"[{"id":1,"name":"afkd/claimed"}]"#,
        )
        .patch("/api/v1/repos/acme/widgets/issues/1", REREAD_WON)
        .post("/api/v1/repos/acme/widgets/issues/1/labels", "[]")
        .start();
    let mut config = cfg(&forge, vec![], vec![], vec![], 1);
    config.repo = String::new();
    config.org = "acme".into();
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(
        forge.saw("GET", "/orgs/acme/repos"),
        "an org poll resolves the org's repos first"
    );
    assert_eq!(runner.seen().len(), 1, "then claims the eligible issue");
}

#[test]
fn max_attempts_retries_a_faulting_run_then_finishes() {
    let forge = forge_with(ELIGIBLE);
    let config = cfg(&forge, vec![], vec![LifecycleAction::Close], vec![], 2);
    // First attempt faults, second proceeds → two runs, then on_done close.
    let runner = ScriptRunner::new([Signal::Fault("first".into()), Signal::Proceed]);
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert_eq!(runner.seen().len(), 2, "the faulting attempt was retried");
    assert!(
        forge.saw_body("PATCH", "/issues/1", "closed"),
        "the clean retry closed the issue on_done"
    );
}

// --- The `discuss_with` reply gate, over the wire ---

/// A comment thread on issue #1 as Gitea serves it. `updated_at` is what the tail
/// boundary compares, so the times are the whole fixture.
const THREAD_BOT_LAST: &str = r#"[
  {"id":6742,"body":"The token expires mid-retry — see §4 🙏","user":{"login":"robertreviewer"},"updated_at":"2026-07-20T09:00:00Z"},
  {"id":6743,"body":"Proposed fix: cap the backoff at 30s.\n\n    max_backoff = 30\n","user":{"login":"bot"},"updated_at":"2026-07-20T09:05:00Z"}
]"#;

/// The same thread before afkd ever spoke: first sight.
const THREAD_FIRST_SIGHT: &str = r#"[
  {"id":6742,"body":"The token expires mid-retry — see §4 🙏","user":{"login":"robertreviewer"},"updated_at":"2026-07-20T09:00:00Z"}
]"#;

/// `forge_with` plus a comments endpoint and a comment POST route — the two calls
/// the gate and its backstop add.
fn forge_with_comments(thread: &str) -> Forge {
    Forge::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .get("/api/v1/repos/acme/widgets/issues", ELIGIBLE)
        .get("/api/v1/repos/acme/widgets/issues/1", REREAD_WON)
        .get("/api/v1/repos/acme/widgets/issues/1/comments", thread)
        .get(
            "/api/v1/repos/acme/widgets/labels",
            r#"[{"id":1,"name":"afkd/claimed"}]"#,
        )
        .patch("/api/v1/repos/acme/widgets/issues/1", REREAD_WON)
        .post("/api/v1/repos/acme/widgets/issues/1/labels", "[]")
        // The POST answers the created comment, as Gitea does — the client now
        // decodes the reply rather than discarding it.
        .post(
            "/api/v1/repos/acme/widgets/issues/1/comments",
            r#"{"id":6744,"body":"reviewed, nothing to add","user":{"login":"bot"},
                "created_at":"2026-07-20T09:10:00Z","updated_at":"2026-07-20T09:10:00Z"}"#,
        )
        .delete("/api/v1/repos/acme/widgets/issues/1/labels/1", "{}")
        .start()
}

#[test]
fn discuss_with_does_not_reclaim_an_issue_the_bot_answered_last() {
    // The wild bug, over the wire: an eligible, NOT parked issue whose newest
    // comment is the bot's own. With the gate set the poll reads the thread and
    // claims nothing — no assign PATCH, no run — so the bot cannot answer itself.
    let forge = forge_with_comments(THREAD_BOT_LAST);
    let config = GiteaConfig {
        discuss_with: Some(DiscussWith::Anyone),
        ..cfg(&forge, vec![], vec![], vec![], 1)
    };
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(
        forge.saw("GET", "/issues/1/comments"),
        "the gate read the comment tail"
    );
    assert!(
        runner.seen().is_empty(),
        "the answered issue did not re-fire"
    );
    assert!(
        !forge.saw_body("PATCH", "/issues/1", "bot"),
        "nothing was claimed; captured={:?}",
        forge.captured()
    );
}

#[test]
fn a_silent_discuss_turn_posts_the_backstop_over_the_wire() {
    // First sight (afkd never commented) fires unconditionally; the turn posts
    // nothing itself, so the backstop reclaims last-speaker with a real POST.
    let forge = forge_with_comments(THREAD_FIRST_SIGHT);
    let config = GiteaConfig {
        discuss_with: Some(DiscussWith::Logins(vec!["robertreviewer".into()])),
        ..cfg(&forge, vec![], vec![], vec![], 1)
    };
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert_eq!(runner.seen().len(), 1, "first sight fires");
    assert!(
        forge.saw_body("POST", "/issues/1/comments", "reviewed, nothing to add"),
        "the silent turn posted one backstop comment; captured={:?}",
        forge.captured()
    );
}
