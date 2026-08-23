//! Integration coverage of the **`GithubIssueTrigger` public surface driven over
//! the real `Github` HTTP client** against a crate-local loopback forge — the
//! ADR-0041 GitHub parallel. Distinct from the in-src `MockClient` trigger tests
//! (which bypass HTTP) and the in-src `client.rs` `Stub` tests (one endpoint each):
//! here the whole poll → claim (post the `[afkd-claim]` marker, settle, re-read,
//! decide) → status label → run → finish/fail flow runs through the trigger *and*
//! the real REST client *and* the wire.
//!
//! GitHub specifics exercised: **host → GHES base resolution** — a non-`github.com`
//! host (our `http://127.0.0.1:PORT` loopback) resolves to `…/api/v3`
//! (`github_api_base`), which every captured path carries; additive assignment
//! (`POST …/assignees`) with a `DELETE …/assignees` release; label add/remove by
//! name; and the **repo-scoped** `DELETE …/issues/comments/{id}` a marker release
//! rides.
//!
//! Every fire is made deterministic by a scripted `Clock` (one `Elapsed` to arm the
//! poll, one for the claim's settle, then `Interrupted`) and a scripted
//! `ScriptRunner`, so there is no timing race.
//!
//! **The stateless-router trap.** The loopback answers every `GET …/comments` with
//! one fixed body, so that body must contain our own marker under **the id the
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

use afkd_github::{Github, GithubConfig, GithubIssueTrigger, LifecycleAction};

/// One eligible open issue #1 (source label, no claimed label, unassigned).
const ELIGIBLE: &str = r#"[{"number":1,"title":"Fix","body":"do it","state":"open","labels":[{"name":"afkd/ready"}],"assignees":[]}]"#;

/// The single-issue read the assignee verbs make. The claim itself no longer reads
/// or writes the issue at all.
const ISSUE_UNASSIGNED: &str =
    r#"{"number":1,"title":"Fix","body":"do it","state":"open","labels":[],"assignees":[]}"#;

/// The id the claim's `POST …/comments` hands back — and so the id the re-read must
/// carry our marker under, and the one the release `DELETE`s.
const CLAIM_ID: u64 = 6744;

/// Our own claim marker, as the `POST` answers it and as it appears in the re-read.
const OUR_MARKER: &str = r#"{"id":6744,"body":"[afkd-claim] owner=bot","user":{"login":"bot"},
     "created_at":"2026-07-20T09:06:00Z","updated_at":"2026-07-20T09:06:00Z"}"#;

/// A rival's marker, posted a minute before ours — still well inside
/// `CLAIM_LIFETIME`, so it is live and strictly earlier in the order: we lose.
const RIVAL_MARKER: &str = r#"{"id":6700,"body":"[afkd-claim] owner=other-bot","user":{"login":"other-bot"},
     "created_at":"2026-07-20T09:05:00Z","updated_at":"2026-07-20T09:05:00Z"}"#;

// Endpoints hang off the GHES-resolved `…/api/v3` base (the loopback host is not
// github.com, so `github_api_base` treats it as GitHub Enterprise Server).
const ISSUES_PATH: &str = "/api/v3/repos/acme/widgets/issues";
const ISSUE_PATH: &str = "/api/v3/repos/acme/widgets/issues/1";
const COMMENTS_PATH: &str = "/api/v3/repos/acme/widgets/issues/1/comments";

/// A `GET …/comments` body from the comment objects `items`, in order.
fn thread(items: &[&str]) -> String {
    format!("[{}]", items.join(","))
}

/// A forge answering the standard poll→claim script for `issue_list`, with the
/// re-read carrying our marker alone (so the claim is won).
fn forge_with(issue_list: &str) -> Forge {
    forge_with_thread(issue_list, &thread(&[OUR_MARKER]))
}

/// [`forge_with`] over an explicit comment thread — the body the claim's re-read
/// decides from.
fn forge_with_thread(issue_list: &str, comments: &str) -> Forge {
    Forge::builder()
        .get("/api/v3/user", r#"{"login":"bot"}"#)
        .get(ISSUES_PATH, issue_list)
        // Read by `assign_me`/`unassign` only — the claim is a marker now.
        .get(ISSUE_PATH, ISSUE_UNASSIGNED)
        // The claim's marker post; GitHub answers with the created comment, and its
        // id is what the claim recognises itself by.
        .post(COMMENTS_PATH, OUR_MARKER)
        .get(COMMENTS_PATH, comments)
        // The marker release (lost race, abandon, or run end). Repo-scoped, per
        // GitHub's own path shape.
        .delete(
            &format!("/api/v3/repos/acme/widgets/issues/comments/{CLAIM_ID}"),
            "{}",
        )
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
        follow_comments: None,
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
    // Two `Elapsed`s — the poll arms at zero, then the claim settles — and
    // interrupted forever after. The drive loop leaves on the interrupt, so an
    // exhausted `FakeClock::interrupting` ends it deterministically.
    let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed]);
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
        forge.saw_body("POST", "/issues/1/comments", "[afkd-claim] owner=bot"),
        "the claim marker was posted over the wire; captured={:?}",
        forge.captured()
    );
    assert!(
        forge.saw("GET", "/issues/1/comments"),
        "the claim re-read the comment log it decides from"
    );
    assert!(
        forge.saw_body("POST", "/issues/1/labels", "afkd/claimed"),
        "a won claim shows its status label even with no on_claim block"
    );
    // The claim never writes an assignee: with no `on_claim` block nothing POSTs one.
    assert!(
        !forge.saw("POST", "/issues/1/assignees"),
        "the claim is a marker, not an assignee write; captured={:?}",
        forge.captured()
    );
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
fn a_lost_claim_race_releases_the_marker_and_runs_nothing() {
    // The re-read carries an earlier, still-live rival marker beside ours, so
    // `won_claim` is false: the trigger deletes its own marker and never runs the
    // unit — and never applies the status label either.
    let forge = forge_with_thread(ELIGIBLE, &thread(&[RIVAL_MARKER, OUR_MARKER]));
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(runner.seen().is_empty(), "a lost race runs nothing");
    // It reached and lost the race: the marker was posted, the log re-read, and
    // then *our* marker (by its own id) taken back.
    assert!(forge.saw_body("POST", "/issues/1/comments", "[afkd-claim] owner=bot"));
    assert!(forge.saw("GET", "/issues/1/comments"));
    assert!(
        forge.saw("DELETE", &format!("/issues/comments/{CLAIM_ID}")),
        "the lost claim released its own marker; captured={:?}",
        forge.captured()
    );
    assert!(
        !forge.saw_body("POST", "/issues/1/labels", "afkd/claimed"),
        "a lost claim shows no status"
    );
}

/// A won claim's marker is released at **run end** too: the finished unit leaves no
/// marker to out-order the next claim, and the release rides the same repo-scoped
/// `DELETE …/issues/comments/{id}` the lost path does.
#[test]
fn a_finished_run_releases_its_claim_marker() {
    let forge = forge_with(ELIGIBLE);
    let config = cfg(&forge, vec![], vec![LifecycleAction::Close], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert_eq!(runner.seen().len(), 1, "the unit ran");
    assert!(
        forge.saw("DELETE", &format!("/issues/comments/{CLAIM_ID}")),
        "the finished run deleted its marker; captured={:?}",
        forge.captured()
    );
}

#[test]
fn an_already_claimed_issue_is_not_reclaimed() {
    // The eligibility gate over the wire: an issue another afkd already holds carries
    // `afkd/claimed`, so the poll skips it — no marker posted, no fire.
    let claimed = r#"[{"number":1,"title":"Fix","body":"","state":"open","labels":[{"name":"afkd/ready"},{"name":"afkd/claimed"}],"assignees":[{"login":"someone"}]}]"#;
    let forge = forge_with(claimed);
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(runner.seen().is_empty(), "a claimed issue is skipped");
    assert!(
        !forge.saw("POST", "/issues/1/comments"),
        "never re-claimed; captured={:?}",
        forge.captured()
    );
}

/// An eligible issue that also carries a **human** assignee is
/// claimed and run. The assignee set never reaches the decision — under the old
/// predicate this issue was added-to, judged lost and released on every poll — and
/// the release path is never touched, so the person keeps their assignment.
#[test]
fn an_issue_a_human_is_assigned_to_is_still_claimed() {
    let human_assigned = r#"[{"number":1,"title":"Fix","body":"do it","state":"open","labels":[{"name":"afkd/ready"}],"assignees":[{"login":"robertreviewer"}]}]"#;
    let forge = forge_with(human_assigned);
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert_eq!(
        runner.seen().len(),
        1,
        "a person on the issue is not a rival claimant"
    );
    assert!(
        !forge.saw("DELETE", "/issues/1/assignees"),
        "and their assignment is never taken back; captured={:?}",
        forge.captured()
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
