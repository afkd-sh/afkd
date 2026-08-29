//! Integration coverage of the **`GiteaIssueTrigger` public surface driven over
//! the real `Gitea` HTTP client** against a crate-local loopback forge
//! (`afkd_forge::testutil::Forge`). This is distinct from the two existing in-src suites: the
//! `trigger_issue.rs` `#[cfg(test)] mod tests` drives a `MockClient` that bypasses
//! HTTP entirely, and `client.rs`'s `http_tests` pin one endpoint each without any
//! trigger logic. Here the **whole** poll → claim (post the marker, settle, re-read,
//! decide) → status label → run → finish/fail flow runs through the trigger *and*
//! the real REST client *and* the wire — the client↔trigger contract neither of the
//! others exercises.
//!
//! Every fire is made deterministic by a scripted `Clock` (one `Elapsed` to arm the
//! poll, one for the claim's settle, then `Interrupted`) and a scripted
//! `StepsRunner`, so there is no timing race: the forge answers a fixed script and
//! the captured requests are asserted after `drive` returns (its `thread::scope`
//! joins the unit thread first).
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

use afkd_gitea::{DiscussWith, Gitea, GiteaConfig, GiteaIssueTrigger, LifecycleAction};

/// One eligible open issue #1 (source label, no claimed label, unassigned).
const ELIGIBLE: &str = r#"[{"number":1,"title":"Fix","body":"do it","state":"open","labels":[{"id":9,"name":"afkd/ready"}],"assignees":[]}]"#;

/// The issue as `assign_me`/`unassign` read it before the claim's status write:
/// nobody assigned, so `assign_me` really does `PATCH`.
const ISSUE_UNASSIGNED: &str =
    r#"{"number":1,"title":"Fix","body":"do it","state":"open","assignees":[],"labels":[]}"#;

/// The same issue once afkd is assigned — the state `unassign` reads at run end.
/// (The loopback is a stateless router, so a test picks the one its moment sees.)
const ISSUE_ASSIGNED: &str = r#"{"number":1,"title":"Fix","body":"do it","state":"open","assignees":[{"login":"bot"}],"labels":[]}"#;

/// The labels the repository **defines**, as a repo afkd has already claimed in has
/// them: both managed labels present and plain — never `exclusive`, which Gitea
/// would strip off the issue at the next add in the same scope.
const REPO_LABELS: &str = r#"[{"id":1,"name":"afkd/claimed","exclusive":false},
     {"id":2,"name":"afkd/awaiting-reply","exclusive":false},
     {"id":9,"name":"afkd/ready","exclusive":false}]"#;

/// What a label `POST …/issues/1/labels` answers: the issue's **resulting** label
/// list.
const LABELS_AFTER_ADD: &str = r#"[{"id":9,"name":"afkd/ready"},
     {"id":1,"name":"afkd/claimed","exclusive":false}]"#;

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
/// **and** the `discuss_with` tail gate both read.
fn forge_with_thread(issue_list: &str, comments: &str) -> Forge {
    forge_full(issue_list, comments, ISSUE_UNASSIGNED)
}

/// The whole script, with the single-issue read (`assign_me`/`unassign`'s input)
/// spelled out too.
fn forge_full(issue_list: &str, comments: &str, issue: &str) -> Forge {
    Forge::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .get("/api/v1/repos/acme/widgets/issues", issue_list)
        .get("/api/v1/repos/acme/widgets/issues/1", issue)
        .get("/api/v1/repos/acme/widgets/issues/1/comments", comments)
        // The claim's marker post; Gitea answers with the created comment, and its
        // id is what the claim recognises itself by.
        .post("/api/v1/repos/acme/widgets/issues/1/comments", OUR_MARKER)
        // The marker release (lost race, abandon, or run end). Repo-scoped, per
        // Gitea's own path shape.
        .delete(
            &format!("/api/v1/repos/acme/widgets/issues/comments/{CLAIM_ID}"),
            "{}",
        )
        .get("/api/v1/repos/acme/widgets/labels", REPO_LABELS)
        .patch("/api/v1/repos/acme/widgets/issues/1", ISSUE_ASSIGNED)
        .post(
            "/api/v1/repos/acme/widgets/issues/1/labels",
            LABELS_AFTER_ADD,
        )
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
        follow_comments: None,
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
    // The claim never writes an assignee: with no `on_claim` block nothing PATCHes.
    assert!(
        !forge.saw("PATCH", "/issues/1"),
        "the claim is a marker, not an assignee write; captured={:?}",
        forge.captured()
    );
}

/// The card's own repository, over the wire: `GET …/labels` answers `[]`, so the
/// repo defines **no** `afkd/claimed`. The trigger creates it — non-exclusive, with
/// a colour, on the repo-scoped labels path — before it claims, and only then does
/// the issue run. Without the create, Gitea would drop the status write under a
/// `200` and every poll would claim the same issue again.
#[test]
fn a_repo_without_the_claim_label_creates_it_before_claiming() {
    let forge = Forge::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .get("/api/v1/repos/acme/widgets/issues", ELIGIBLE)
        .get("/api/v1/repos/acme/widgets/issues/1", ISSUE_UNASSIGNED)
        .get(
            "/api/v1/repos/acme/widgets/issues/1/comments",
            &thread(&[OUR_MARKER]),
        )
        .post("/api/v1/repos/acme/widgets/issues/1/comments", OUR_MARKER)
        .delete(
            &format!("/api/v1/repos/acme/widgets/issues/comments/{CLAIM_ID}"),
            "{}",
        )
        // The repository defines nothing at all — the state that produced four pull
        // requests for one issue.
        .get("/api/v1/repos/acme/widgets/labels", "[]")
        .post(
            "/api/v1/repos/acme/widgets/labels",
            r#"{"id":1,"name":"afkd/claimed","exclusive":false}"#,
        )
        .post(
            "/api/v1/repos/acme/widgets/issues/1/labels",
            LABELS_AFTER_ADD,
        )
        .start();
    let config = cfg(&forge, vec![], vec![], vec![], 1);
    let runner = ScriptRunner::proceeding();
    let rec = RecordingReporter::shared();

    drive(&forge, &config, &runner, &rec);

    assert!(
        forge.saw("GET", "/repos/acme/widgets/labels"),
        "the claim path read the repo's label set; captured={:?}",
        forge.captured()
    );
    assert!(
        forge.saw_body("POST", "/repos/acme/widgets/labels", "afkd/claimed"),
        "the missing gate label was created; captured={:?}",
        forge.captured()
    );
    assert!(
        forge.saw_body("POST", "/repos/acme/widgets/labels", r#""exclusive":false"#),
        "…as a plain, non-exclusive label; captured={:?}",
        forge.captured()
    );
    assert!(
        forge.saw_body("POST", "/repos/acme/widgets/labels", "afkd/awaiting-reply"),
        "and so was the park's label, in the same pass"
    );
    assert!(
        forge.saw_body("POST", "/issues/1/labels", "afkd/claimed"),
        "then the claim wrote its gate onto the issue"
    );
    assert_eq!(runner.seen().len(), 1, "the issue ran exactly once");
    assert!(
        !rec.saw("crashed:"),
        "a repo afkd can set up itself is no crash; events={:?}",
        rec.events()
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
    // The issue read answers "assigned to bot" — the state `on_claim { assign_me }`
    // leaves behind and `unassign` acts on.
    let forge = forge_full(ELIGIBLE, &thread(&[OUR_MARKER]), ISSUE_ASSIGNED);
    let config = cfg(
        &forge,
        vec![LifecycleAction::AssignMe],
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
        .get("/api/v1/repos/acme/widgets/issues/1", ISSUE_ASSIGNED)
        .get(
            "/api/v1/repos/acme/widgets/issues/1/comments",
            &thread(&[OUR_MARKER]),
        )
        .post("/api/v1/repos/acme/widgets/issues/1/comments", OUR_MARKER)
        .delete(
            &format!("/api/v1/repos/acme/widgets/issues/comments/{CLAIM_ID}"),
            "{}",
        )
        .get("/api/v1/repos/acme/widgets/labels", REPO_LABELS)
        .patch("/api/v1/repos/acme/widgets/issues/1", ISSUE_ASSIGNED)
        .post(
            "/api/v1/repos/acme/widgets/issues/1/labels",
            LABELS_AFTER_ADD,
        )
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

/// A human's word on issue #1 as Gitea serves it. `updated_at` is what the tail
/// boundary compares, so the times are the whole fixture.
const HUMAN_ASKED: &str = r#"{"id":6742,"body":"The token expires mid-retry — see §4 🙏","user":{"login":"robertreviewer"},
     "created_at":"2026-07-20T09:00:00Z","updated_at":"2026-07-20T09:00:00Z"}"#;

/// afkd's own answer, the tail boundary a re-fire is measured from.
const BOT_ANSWERED: &str = r#"{"id":6743,"body":"Proposed fix: cap the backoff at 30s.\n\n    max_backoff = 30\n","user":{"login":"bot"},
     "created_at":"2026-07-20T09:05:00Z","updated_at":"2026-07-20T09:05:00Z"}"#;

#[test]
fn discuss_with_does_not_reclaim_an_issue_the_bot_answered_last() {
    // The wild bug, over the wire: an eligible, NOT parked issue whose newest
    // conversational comment is the bot's own. With the gate set the poll reads the
    // thread and claims nothing — no marker posted, no run — so the bot cannot
    // answer itself. Our marker sits in the fixture too (a stranded one from a
    // previous round) and must not change that: a marker is not a reply.
    let forge = forge_with_thread(
        ELIGIBLE,
        &thread(&[HUMAN_ASKED, BOT_ANSWERED, RIVAL_MARKER]),
    );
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
        !forge.saw("POST", "/issues/1/comments"),
        "a candidate the scan rejects is never posted to; captured={:?}",
        forge.captured()
    );
}

#[test]
fn a_silent_discuss_turn_posts_the_backstop_over_the_wire() {
    // First sight (afkd never commented) fires unconditionally; the turn posts
    // nothing itself, so the backstop reclaims last-speaker with a real POST — even
    // though afkd's *claim marker* is newer than everything on the thread, because a
    // marker is bookkeeping, not a word.
    let forge = forge_with_thread(ELIGIBLE, &thread(&[HUMAN_ASKED, OUR_MARKER]));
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
    assert!(
        forge.saw("DELETE", &format!("/issues/comments/{CLAIM_ID}")),
        "and the finished run released its claim marker; captured={:?}",
        forge.captured()
    );
}
