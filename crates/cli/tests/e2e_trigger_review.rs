//! End-to-end **PR/MR-review-trigger** tests: the three review triggers
//! (`gitea_pr_review`, `github_pr_review`, `gitlab_mr_review`) driven through the
//! whole `afkd` binary against a **loopback forge** (`common::loopback`), with the
//! trigger's endpoint pointed at `127.0.0.1:PORT` and `poll_interval` set to a
//! tick, so the real poll → eligibility → claim → move-on-start → run → terminal
//! loop runs with **no live network**. The observable side effect is a step-written
//! marker in the service root; the forge assertions read the loopback's captured
//! requests.
//!
//! This is the review-path sibling of `e2e_trigger_forge.rs` (the gitea **issue**
//! trigger): a new file because the review path has a different config surface
//! (`author_me`, no `source_label`), a different eligibility rule (human feedback
//! newer than the bot's own last word, not a label filter), and three vendors.
//!
//! Tests **1–3 are per-vendor** (gitea PR / github PR / gitlab MR), giving each
//! vendor's routing + claim signature binary-level coverage. Tests **4–8 exercise
//! the shared, vendor-neutral decision logic** (no-eligible-work, idle skip,
//! lost-claim release, `on_done`/`on_fail` dispatch) against the gitea loopback —
//! its routing is already proven by the issue suite, so it is the representative
//! vendor for the shared paths.
//!
//! These reuse the sentinel-guard + `wait_or_kill` idioms from `common`, so the
//! observable artifact is invariant to how many times the interval polls.

mod common;

use std::path::Path;
use std::time::Duration;

use common::loopback::Loopback;
use common::*;

// --- Config builders (one `trigger <kind>` block per vendor). ----------------

/// The base config for a gitea-PR-review-triggered service rooted at `dir`, polling
/// the loopback `forge` every 100 ms for the bot's own open PRs (`author_me`), with
/// the given `on_claim`/`on_done`/`on_fail` blocks and `on_trigger` body.
fn gitea_review_config(dir: &Path, forge: &Loopback, lifecycle: &str, on_trigger: &str) -> String {
    format!(
        r#"
        service worker {{
          work_dir "{root}"
          trigger gitea_pr_review {{
            base_url "{base}"
            repo "acme/widgets"
            token "PAT"
            author_me
            poll_interval 100ms
            {lifecycle}
          }}
          run {{ {on_trigger} }}
        }}
        "#,
        root = dir.display(),
        base = forge.base_url(),
    )
}

/// The base config for a github-PR-review-triggered service. GitHub's endpoint key
/// is `host` (a non-`github.com` host resolves to `{host}/api/v3`, the GHES base),
/// not `base_url`.
fn github_review_config(dir: &Path, forge: &Loopback, lifecycle: &str, on_trigger: &str) -> String {
    format!(
        r#"
        service worker {{
          work_dir "{root}"
          trigger github_pr_review {{
            host "{base}"
            repo "acme/widgets"
            token "PAT"
            author_me
            poll_interval 100ms
            {lifecycle}
          }}
          run {{ {on_trigger} }}
        }}
        "#,
        root = dir.display(),
        base = forge.base_url(),
    )
}

/// The base config for a gitlab-MR-review-triggered service. GitLab addresses a
/// `project` (URL-encoded to `acme%2Fwidgets` on the wire) rather than a `repo`.
fn gitlab_review_config(dir: &Path, forge: &Loopback, lifecycle: &str, on_trigger: &str) -> String {
    format!(
        r#"
        service worker {{
          work_dir "{root}"
          trigger gitlab_mr_review {{
            base_url "{base}"
            project "acme/widgets"
            token "PAT"
            author_me
            poll_interval 100ms
            {lifecycle}
          }}
          run {{ {on_trigger} }}
        }}
        "#,
        root = dir.display(),
        base = forge.base_url(),
    )
}

/// A controlled `$HOME`/root tempdir seeded with the config `build`s from its own
/// path (so the marker lands in the service root), mirroring `dir_for_gitea`.
fn dir_for_review(
    forge: &Loopback,
    lifecycle: &str,
    on_trigger: &str,
    build: fn(&Path, &Loopback, &str, &str) -> String,
) -> tempfile::TempDir {
    let dir = dir_with_config("placeholder");
    std::fs::write(
        dir.path().join(".afkd").join("afkd.conf"),
        build(dir.path(), forge, lifecycle, on_trigger),
    )
    .expect("write review config");
    dir
}

// --- Per-vendor loopback forges. ---------------------------------------------

/// A gitea loopback whose authenticated user is `bot`, listing `pulls` as the open
/// PRs, serving `comments` on PR #1 (its eligibility feedback) and no reviews, and
/// answering the claim re-read (`GET /issues/1`) with `reread` — the sole knob that
/// decides won vs lost. The lost-race release routes (`GET …/labels` id resolve +
/// the by-id `DELETE`) are present so a lost claim is served deterministically.
fn gitea_forge(pulls: &str, comments: &str, reread: &str) -> Loopback {
    Loopback::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .get("/api/v1/repos/acme/widgets/pulls", pulls)
        .get("/api/v1/repos/acme/widgets/issues/1/comments", comments)
        .get("/api/v1/repos/acme/widgets/pulls/1/reviews", "[]")
        // The claim writes (assign + label) and the re-read all hang off the issue
        // index; the caller's `reread` decides whether it reflects us or a rival.
        .patch("/api/v1/repos/acme/widgets/issues/1", reread)
        .post("/api/v1/repos/acme/widgets/issues/1/labels", "[]")
        .get("/api/v1/repos/acme/widgets/issues/1", reread)
        // The lost-race release: resolve the claimed-label id, then remove by id.
        .get(
            "/api/v1/repos/acme/widgets/labels",
            r#"[{"id":1,"name":"afkd/claimed"}]"#,
        )
        .delete("/api/v1/repos/acme/widgets/issues/1/labels/1", "{}")
        .start()
}

/// A github loopback (GHES `/api/v3` base). Assignment rides a **dedicated**
/// `…/issues/1/assignees` POST, not the issue PATCH — the vendor divergence test 2
/// pins. Only the won-claim path is served (tests 4–8 use gitea).
fn github_forge(pulls: &str, comments: &str, reread: &str) -> Loopback {
    Loopback::builder()
        .get("/api/v3/user", r#"{"login":"bot"}"#)
        .get("/api/v3/repos/acme/widgets/pulls", pulls)
        .get("/api/v3/repos/acme/widgets/issues/1/comments", comments)
        .get("/api/v3/repos/acme/widgets/pulls/1/reviews", "[]")
        .post("/api/v3/repos/acme/widgets/issues/1/assignees", "{}")
        .post("/api/v3/repos/acme/widgets/issues/1/labels", "[]")
        .get("/api/v3/repos/acme/widgets/issues/1", reread)
        .start()
}

/// A gitlab loopback (`/api/v4`). The whole lifecycle rides one `PUT` on the MR
/// path, assignment writes numeric `assignee_ids`, and MR feedback is **notes**
/// (there is no separate review list). The authenticated user carries an id so the
/// claim (by id) and `author_me` (by username) both resolve.
fn gitlab_forge(mrs: &str, notes: &str, reread: &str) -> Loopback {
    Loopback::builder()
        .get("/api/v4/user", r#"{"id":1,"username":"bot"}"#)
        .get("/api/v4/projects/acme%2Fwidgets/merge_requests", mrs)
        .get(
            "/api/v4/projects/acme%2Fwidgets/merge_requests/1/notes",
            notes,
        )
        // The claim's assign + label writes both PUT the MR path; the re-read GETs
        // it. `reread` supplies the assignees the won/lost decision reads.
        .put("/api/v4/projects/acme%2Fwidgets/merge_requests/1", reread)
        .get("/api/v4/projects/acme%2Fwidgets/merge_requests/1", reread)
        .start()
}

// --- Fixture JSON shapes. ----------------------------------------------------

/// One open PR authored by the bot (so `author_me` keeps it), on a head branch.
const GITEA_OPEN_PR: &str =
    r#"[{"number":1,"title":"PR","head":{"ref":"feature/x"},"user":{"login":"bot"}}]"#;
/// One open MR authored by the bot, on a source branch (gitlab shape).
const GITLAB_OPEN_MR: &str = r#"[{"iid":1,"title":"MR","source_branch":"feature/x","author":{"id":1,"username":"bot"},"state":"opened"}]"#;

/// One **human** comment with a parseable RFC-3339 stamp: with an empty watermark
/// (first round, no bot comment) it counts as new feedback ⇒ eligible.
const GITEA_HUMAN_COMMENT: &str = r#"[{"id":1,"body":"please rename the flag","user":{"login":"human"},"updated_at":"2026-06-27T12:34:56Z"}]"#;
/// The gitlab-notes analogue (author is an id+username, feedback is a note).
const GITLAB_HUMAN_NOTE: &str = r#"[{"id":1,"body":"please rename the flag","author":{"id":99,"username":"human"},"updated_at":"2026-06-27T12:34:56Z"}]"#;

/// The **idle** fixture: the bot's own comment is *newer* than the human's, so the
/// watermark is at/after the human feedback ⇒ `pr_has_new_feedback` is false and the
/// PR drops out before any claim (test 5).
const GITEA_IDLE_COMMENTS: &str = r#"[{"id":1,"body":"please rename the flag","user":{"login":"human"},"updated_at":"2026-06-27T12:34:56Z"},{"id":2,"body":"done","user":{"login":"bot"},"updated_at":"2026-06-28T00:00:00Z"}]"#;

/// The claim re-read showing PR #1 assigned to **us** (`bot`) with no rival ⇒ the
/// claim is **won** (gitea/github, matched by login).
const GITEA_WON_REREAD: &str =
    r#"{"number":1,"title":"PR","state":"open","assignees":[{"login":"bot"}],"labels":[]}"#;
/// The claim re-read showing a **rival** assignee ⇒ the claim is **lost** and
/// released. The stateless router answers every re-read with this body.
const GITEA_RIVAL_REREAD: &str =
    r#"{"number":1,"title":"PR","state":"open","assignees":[{"login":"rival"}],"labels":[]}"#;
/// The gitlab won re-read: the item's `assignees` carry the bot's **id** (1), which
/// `won_claim` matches (usernames are irrelevant to the id-based decision).
const GITLAB_WON_REREAD: &str = r#"{"iid":1,"assignees":[{"id":1,"username":"me/bot"}]}"#;

/// The idempotent guarded body: only the first fire does work and touches the marker.
const GUARDED_BODY: &str = r#"if run_cmd "test ! -f done.marker" { run_cmd "echo fired > out.txt"; run_cmd "touch done.marker" }"#;

/// Spawn the service, watch for `marker` to stay **absent** through a bounded
/// window (proving no fire), then drain on `SIGINT` and assert a clean shutdown.
/// Copied from `e2e_trigger_forge.rs` (it belongs to the test file, not `common`).
fn expect_no_fire(dir: &Path, marker: &str) -> std::process::Output {
    let child = spawn_headless(dir, &[]);
    let fired = wait_for(&dir.join(marker), Duration::from_millis(800));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        !fired,
        "the service fired when it should not have; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

// --- Tests 1–3: per-vendor claim-and-run. ------------------------------------

/// gitea: an eligible open PR (mine, with human feedback newer than the bot's word)
/// is claimed (assignee `PATCH` on its issue index) and its `on_trigger` body runs,
/// producing the marker — all through the real binary against the loopback forge.
#[test]
fn gitea_pr_review_claims_an_eligible_pr_and_runs_it() {
    let forge = gitea_forge(GITEA_OPEN_PR, GITEA_HUMAN_COMMENT, GITEA_WON_REREAD);
    let dir = dir_for_review(
        &forge,
        r#"on_claim { assign_me }"#,
        GUARDED_BODY,
        gitea_review_config,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "out.txt"), "fired");
    assert!(
        forge.saw("GET", "/repos/acme/widgets/pulls"),
        "the forge was polled for open PRs"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/1", "bot"),
        "the eligible PR was claimed by assigning the bot"
    );
}

/// github: same shape as gitea, but the poll rides the GHES `/api/v3` base and the
/// claim assigns through github's **dedicated** `…/assignees` POST (not the issue
/// PATCH) — the vendor's divergent claim signature.
#[test]
fn github_pr_review_claims_an_eligible_pr_and_runs_it() {
    let forge = github_forge(GITEA_OPEN_PR, GITEA_HUMAN_COMMENT, GITEA_WON_REREAD);
    let dir = dir_for_review(
        &forge,
        r#"on_claim { assign_me }"#,
        GUARDED_BODY,
        github_review_config,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "out.txt"), "fired");
    assert!(
        forge.saw("GET", "/api/v3/repos/acme/widgets/pulls"),
        "the forge was polled for open PRs (GHES /api/v3 base)"
    );
    assert!(
        forge.saw_body("POST", "/issues/1/assignees", "bot"),
        "the eligible PR was claimed via github's dedicated assignee POST"
    );
}

/// gitlab: an eligible open MR (mine, with a human note newer than the bot's word)
/// is claimed via gitlab's numeric-`assignee_ids` `PUT`, and its `on_trigger` body
/// runs — the whole poll → notes-eligibility → claim → run path over `/api/v4`.
#[test]
fn gitlab_mr_review_claims_an_eligible_mr_and_runs_it() {
    let forge = gitlab_forge(GITLAB_OPEN_MR, GITLAB_HUMAN_NOTE, GITLAB_WON_REREAD);
    let dir = dir_for_review(
        &forge,
        r#"on_claim { assign_me }"#,
        GUARDED_BODY,
        gitlab_review_config,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "out.txt"), "fired");
    assert!(
        forge.saw("GET", "/merge_requests"),
        "the forge was polled for open MRs"
    );
    assert!(
        forge.saw_body("PUT", "/merge_requests/1", "assignee_ids"),
        "the eligible MR was claimed via gitlab's assignee_ids PUT"
    );
}

// --- Tests 4–8: shared, vendor-neutral decision logic (gitea loopback). ------

/// No eligible PR → no fire: an empty open-PR list never claims, so the marker
/// never appears and the service drains cleanly on interrupt. The forge is still
/// polled (the no-fire is the eligibility filter, not a dead loop).
#[test]
fn pr_review_no_eligible_pr_does_not_fire() {
    let forge = gitea_forge("[]", GITEA_HUMAN_COMMENT, GITEA_WON_REREAD);
    let dir = dir_for_review(&forge, "", GUARDED_BODY, gitea_review_config);

    let out = expect_no_fire(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.saw("GET", "/repos/acme/widgets/pulls"),
        "the forge was still polled (the no-fire is the eligibility filter, not a dead loop)"
    );
}

/// An idle / already-handled PR (the bot's own comment is the newest, so
/// `pr_has_new_feedback` is false) is filtered out **before any claim**: the forge
/// is polled, but no assignee/claim write is captured and no fire runs.
///
/// The review path has no claimed-label filter (that is the issue trigger's
/// "already claimed"); the only observably distinct claim-free skip is this idle
/// case, so it is what the card's `..._already_claimed_..` name maps onto here.
#[test]
fn pr_review_already_claimed_pr_is_skipped() {
    let forge = gitea_forge(GITEA_OPEN_PR, GITEA_IDLE_COMMENTS, GITEA_WON_REREAD);
    let dir = dir_for_review(&forge, "", GUARDED_BODY, gitea_review_config);

    let out = expect_no_fire(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.saw("GET", "/repos/acme/widgets/pulls"),
        "the forge was polled; the idle PR was filtered by the feedback-delta guard"
    );
    assert!(
        !forge.saw("PATCH", "/issues/1"),
        "an idle PR (the bot replied last) is never claimed"
    );
}

/// Claim lost → no fire, claim released: an eligible PR is claimed (assign + label),
/// but the claim re-read shows a **rival** assignee, so `claim_issue` loses the race,
/// releases the claim, and never fires.
///
/// The lost path always runs the claim (`PATCH bot` + `POST afkd/claimed` + the
/// re-read `GET`) *before* deciding, so the unique positive signature of a **lost**
/// race is the release `DELETE /issues/1/labels/1` (the claimed-label removal). So
/// this test pins: marker **absent**, the release DELETE seen, and the claim was
/// attempted (PATCH `bot`) then re-read (GET) — proving it reached and lost the race.
#[test]
fn pr_review_lost_claim_releases_and_does_not_fire() {
    let forge = gitea_forge(GITEA_OPEN_PR, GITEA_HUMAN_COMMENT, GITEA_RIVAL_REREAD);
    let dir = dir_for_review(
        &forge,
        r#"on_claim { assign_me }"#,
        GUARDED_BODY,
        gitea_review_config,
    );

    // A lost claim never fires, so the guarded marker stays absent through the window.
    let out = expect_no_fire(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.wait_saw("DELETE", "/issues/1/labels/", Duration::from_secs(2)),
        "the lost claim released its claimed label (the DELETE by id)"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/1", "bot"),
        "the claim was attempted (assigned the bot) before losing"
    );
    assert!(
        forge.saw("GET", "/issues/1"),
        "the claim re-read happened (the race was actually run)"
    );
}

/// Terminal lifecycle, clean run: a clean fire applies `on_done { close }`, captured
/// as a `PATCH` that sets the PR's issue state to `closed`. (Production review
/// services configure no `on_done` — a human's merge ends the loop — so this is a
/// test-only config choice purely to observe the clean-run terminal path.)
#[test]
fn pr_review_clean_run_applies_on_done() {
    let forge = gitea_forge(GITEA_OPEN_PR, GITEA_HUMAN_COMMENT, GITEA_WON_REREAD);
    let dir = dir_for_review(
        &forge,
        r#"on_done { close }"#,
        GUARDED_BODY,
        gitea_review_config,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.wait_saw("PATCH", "/issues/1", Duration::from_secs(2)),
        "the PR was patched"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/1", "closed"),
        "on_done set the PR state to closed"
    );
}

/// Terminal lifecycle, faulting run: a faulting `on_trigger` (a `run_cmd "false"`
/// after a sentinel touch) drives `on_fail { unassign }`, captured as a `PATCH`
/// clearing the assignees (`"assignees":[]`) — distinct from the claim's `PATCH`
/// (which assigns `bot`).
#[test]
fn pr_review_faulting_run_applies_on_fail() {
    let forge = gitea_forge(GITEA_OPEN_PR, GITEA_HUMAN_COMMENT, GITEA_WON_REREAD);
    let dir = dir_for_review(
        &forge,
        r#"on_fail { unassign }"#,
        r#"run_cmd "touch fired.marker"; run_cmd "false""#,
        gitea_review_config,
    );

    // `fired.marker` is touched before the faulting step, so once it appears the fire
    // has reached the fault and on_fail has run at least once.
    let out = run_observing(dir.path(), "fired.marker");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.wait_saw("PATCH", "/issues/1", Duration::from_secs(2)),
        "the PR was patched"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/1", r#""assignees":[]"#),
        "on_fail cleared the assignees"
    );
}

/// **Attribution, observed through the real binary.** A PR whose thread carries
/// comments from two distinct humans (plus the bot's own older word) produces a
/// `task.md` that names each speaker, so an agent reading the brief can tell who
/// asked for what. The brief is copied out of the run's scratch dir by the
/// `on_trigger` body — `AFKD_SCRATCH_DIR` is exported to every fire — which is the
/// only way to observe a file the trigger writes and the run then consumes.
///
/// The fixture is a real disagreeing thread: a multi-line body with an indented
/// block, and a non-ASCII author/body — the shapes that break a naive formatter.
#[test]
fn pr_review_brief_attributes_each_comment_to_its_author() {
    // Oldest-first on the wire is *not* the order they must render in: the bot's
    // own comment is dropped, and `álvaro`'s later reply must follow `alice`'s.
    let thread = concat!(
        r#"[{"id":1,"body":"stale, already addressed","user":{"login":"alice"},"updated_at":"2026-06-01T00:00:00Z"},"#,
        r#"{"id":2,"body":"shipping this now","user":{"login":"bot"},"updated_at":"2026-06-02T00:00:00Z"},"#,
        r#"{"id":4,"body":"disagree — the retry path already handles that 🙂","user":{"login":"álvaro"},"updated_at":"2026-06-04T00:00:00Z"},"#,
        r#"{"id":3,"body":"this breaks the retry path when the token expires:\n\n    GET /v1 401\n","user":{"login":"alice"},"updated_at":"2026-06-03T00:00:00Z"}]"#,
    );
    let forge = gitea_forge(GITEA_OPEN_PR, thread, GITEA_WON_REREAD);
    let dir = dir_for_review(
        &forge,
        r#"on_claim { assign_me }"#,
        r#"if run_cmd "test ! -f done.marker" { run_cmd "cp \"$AFKD_SCRATCH_DIR/task.md\" brief.txt"; run_cmd "touch done.marker" }"#,
        gitea_review_config,
    );

    let out = run_observing(dir.path(), "done.marker");
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    let brief = std::fs::read_to_string(dir.path().join("brief.txt")).expect("brief copied out");
    assert_eq!(
        brief,
        "Address review feedback on PR #1.\n\n## New feedback\n\
         \n**alice:** this breaks the retry path when the token expires:\
         \n\n    GET /v1 401\n\
         \n**álvaro:** disagree — the retry path already handles that 🙂\n",
        "each new comment is attributed to its author, oldest-first, bot excluded"
    );
}
