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
        main_conf(dir.path()),
        build(dir.path(), forge, lifecycle, on_trigger),
    )
    .expect("write review config");
    dir
}

// --- Per-vendor loopback forges. ---------------------------------------------

/// A gitea loopback whose authenticated user is `bot`, listing `pulls` as the open
/// PRs, serving `comments` on PR #1 and no reviews, and answering the single-issue
/// read (`GET /issues/1`, what the self-scoped assignee verbs act on) with `issue`.
///
/// `comments` does double duty — it is both the eligibility feedback and the
/// **claim's re-read**, which is the sole knob that decides won vs lost. The
/// loopback routes on path alone, so that body must carry our own marker under the
/// id the marker `POST` returns, or the claim can never find itself and every claim
/// here would be lost.
fn gitea_forge(pulls: &str, comments: &str, issue: &str) -> Loopback {
    Loopback::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .get("/api/v1/repos/acme/widgets/pulls", pulls)
        .get("/api/v1/repos/acme/widgets/issues/1/comments", comments)
        .get("/api/v1/repos/acme/widgets/pulls/1/reviews", "[]")
        // The claim: post the marker (answered with the created comment), then the
        // release delete that every non-winning exit and every run end makes.
        .post("/api/v1/repos/acme/widgets/issues/1/comments", OUR_MARKER)
        .delete(
            &format!("/api/v1/repos/acme/widgets/issues/comments/{CLAIM_ID}"),
            "{}",
        )
        // The status writes hang off the issue index; the caller's `issue` is what
        // `assign_me`/`unassign` read before writing.
        .patch("/api/v1/repos/acme/widgets/issues/1", issue)
        .post(
            "/api/v1/repos/acme/widgets/issues/1/labels",
            // A label POST answers the issue's RESULTING label list, which is
            // the only proof the label landed — Gitea drops a name the repo does
            // not define and still answers success. Both managed names are here,
            // so the claim's gate and the park's marker each verify.
            r#"[{"id":9,"name":"afkd/ready"},{"id":1,"name":"afkd/claimed"},
                {"id":2,"name":"afkd/awaiting-reply"}]"#,
        )
        .get("/api/v1/repos/acme/widgets/issues/1", issue)
        // The claimed-label release: resolve the id, then remove by id.
        .get(
            "/api/v1/repos/acme/widgets/labels",
            // Both afkd-managed labels, defined and plain: the claim path ensures
            // the repository defines them (creating what is missing, refusing an
            // `exclusive` one) before it claims.
            r#"[{"id":1,"name":"afkd/claimed","exclusive":false},
                {"id":2,"name":"afkd/awaiting-reply","exclusive":false}]"#,
        )
        .delete("/api/v1/repos/acme/widgets/issues/1/labels/1", "{}")
        .start()
}

/// A github loopback (GHES `/api/v3` base). Assignment rides a **dedicated**
/// `…/issues/1/assignees` POST, not the issue PATCH — the vendor divergence test 2
/// pins. `comments` does double duty, as gitea's does: it is both the eligibility
/// feedback and the **claim's re-read**, so it must carry our own marker under the
/// id the marker `POST` returns. Only the won-claim path is served (tests 4–8 use
/// gitea).
fn github_forge(pulls: &str, comments: &str, issue: &str) -> Loopback {
    Loopback::builder()
        .get("/api/v3/user", r#"{"login":"bot"}"#)
        .get("/api/v3/repos/acme/widgets/pulls", pulls)
        .get("/api/v3/repos/acme/widgets/issues/1/comments", comments)
        .get("/api/v3/repos/acme/widgets/pulls/1/reviews", "[]")
        // The claim: post the marker (answered with the created comment), then the
        // release delete that every non-winning exit and every run end makes.
        .post("/api/v3/repos/acme/widgets/issues/1/comments", OUR_MARKER)
        .delete(
            &format!("/api/v3/repos/acme/widgets/issues/comments/{CLAIM_ID}"),
            "{}",
        )
        .post("/api/v3/repos/acme/widgets/issues/1/assignees", "{}")
        .post("/api/v3/repos/acme/widgets/issues/1/labels", "[]")
        .get("/api/v3/repos/acme/widgets/issues/1", issue)
        .start()
}

/// A gitlab loopback (`/api/v4`). The whole **status** lifecycle rides one `PUT` on
/// the MR path, assignment writes numeric `assignee_ids`, and MR feedback is
/// **notes** (there is no separate review list). The authenticated user carries an id
/// so the status writes (by id) and `author_me` (by username) both resolve.
///
/// `notes` does double duty, as the other two forges' comment bodies do: it is both
/// the eligibility feedback and the **claim's re-read**, so it must carry our own
/// marker under the id the marker `POST` returns, or the claim can never find itself
/// and every claim here would be lost. GitLab's note delete is **item-scoped**, so
/// the release rides `…/merge_requests/1/notes/{id}`.
fn gitlab_forge(mrs: &str, notes: &str, reread: &str) -> Loopback {
    Loopback::builder()
        .get("/api/v4/user", r#"{"id":1,"username":"bot"}"#)
        .get("/api/v4/projects/acme%2Fwidgets/merge_requests", mrs)
        .get(
            "/api/v4/projects/acme%2Fwidgets/merge_requests/1/notes",
            notes,
        )
        // The claim: post the marker (answered with the created note), then the
        // release delete that every non-winning exit and every run end makes.
        .post(
            "/api/v4/projects/acme%2Fwidgets/merge_requests/1/notes",
            GITLAB_OUR_MARKER,
        )
        .delete(
            &format!("/api/v4/projects/acme%2Fwidgets/merge_requests/1/notes/{CLAIM_ID}"),
            "{}",
        )
        // The status writes PUT the MR path; `reread` is what the assignee verbs read.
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
const HUMAN_COMMENT: &str = r#"{"id":1,"body":"please rename the flag","user":{"login":"human"},"updated_at":"2026-06-27T12:34:56Z"}"#;
/// The bot's own reply, *newer* than the human's: the watermark then sits at/after
/// the feedback ⇒ `feedback::has_new` is false and the PR is idle (test 5).
const BOT_REPLIED: &str =
    r#"{"id":2,"body":"done","user":{"login":"bot"},"updated_at":"2026-06-28T00:00:00Z"}"#;
/// The gitlab-notes analogue (author is an id+username, feedback is a note).
const GITLAB_HUMAN_NOTE: &str = r#"{"id":1,"body":"please rename the flag","author":{"id":99,"username":"human"},"updated_at":"2026-06-27T12:34:56Z"}"#;
/// Our own claim marker in **gitlab's** note shape — a note's author is
/// `"author":{"id":…,"username":…}`, not the forges' `"user":{"login":…}`. Same id
/// and stamps as [`OUR_MARKER`], so one `CLAIM_ID` names the release for all three.
const GITLAB_OUR_MARKER: &str = r#"{"id":6744,"body":"[afkd-claim] owner=bot","author":{"id":1,"username":"bot"},
     "created_at":"2026-06-29T09:06:00Z","updated_at":"2026-06-29T09:06:00Z"}"#;

/// The id the claim's `POST …/comments` hands back — so the id the re-read must
/// carry our marker under, and the one the release `DELETE`s.
const CLAIM_ID: u64 = 6744;
/// Our own claim marker, as the `POST` answers it and as the re-read carries it.
/// The stamps are spelled out: an omitted `created_at` decodes as the epoch, i.e. a
/// claim aged out an eternity ago.
const OUR_MARKER: &str = r#"{"id":6744,"body":"[afkd-claim] owner=bot","user":{"login":"bot"},
     "created_at":"2026-06-29T09:06:00Z","updated_at":"2026-06-29T09:06:00Z"}"#;
/// A rival's marker, posted a minute before ours — live (well inside the 1 h claim
/// lifetime) and strictly earlier in the `(created_at, id)` order, so we lose.
const RIVAL_MARKER: &str = r#"{"id":6700,"body":"[afkd-claim] owner=other-bot","user":{"login":"other-bot"},
     "created_at":"2026-06-29T09:05:00Z","updated_at":"2026-06-29T09:05:00Z"}"#;
/// A rival marker posted *after* ours: later in the order, so it never threatens
/// the claim — the shape for fixtures that need a marker present without losing.
const LATE_RIVAL_MARKER: &str = r#"{"id":6800,"body":"[afkd-claim] owner=other-bot","user":{"login":"other-bot"},
     "created_at":"2026-06-29T09:07:00Z","updated_at":"2026-06-29T09:07:00Z"}"#;
/// [`LATE_RIVAL_MARKER`] in gitlab's note shape.
const GITLAB_LATE_RIVAL_MARKER: &str = r#"{"id":6800,"body":"[afkd-claim] owner=other-bot","author":{"id":99,"username":"other-bot"},
     "created_at":"2026-06-29T09:07:00Z","updated_at":"2026-06-29T09:07:00Z"}"#;

/// A comments/notes body from the comment objects `items`, in order.
fn thread(items: &[&str]) -> String {
    format!("[{}]", items.join(","))
}

/// The claim's default thread: the human's feedback (what makes the PR eligible)
/// plus our own marker (what makes the claim winnable).
fn eligible_thread() -> String {
    thread(&[HUMAN_COMMENT, OUR_MARKER])
}

/// The single-issue read showing PR #1 assigned to **us** (`bot`) — the state
/// `on_claim { assign_me }` leaves, and what `unassign` acts on. Both forges read
/// it for the assignee verbs only; neither claim reads it any more.
const GITEA_WON_REREAD: &str =
    r#"{"number":1,"title":"PR","state":"open","assignees":[{"login":"bot"}],"labels":[]}"#;
/// The same read before the claim's status write: nobody assigned, so `assign_me`
/// really does `PATCH`.
const GITEA_ISSUE_UNASSIGNED: &str =
    r#"{"number":1,"title":"PR","state":"open","assignees":[],"labels":[]}"#;
/// The gitlab single-item read the assignee verbs make before replacing the set:
/// nobody assigned, so `assign_me` really does `PUT`. The claim no longer reads it.
const GITLAB_ISSUE_UNASSIGNED: &str = r#"{"iid":1,"assignees":[]}"#;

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
    let forge = gitea_forge(GITEA_OPEN_PR, &eligible_thread(), GITEA_ISSUE_UNASSIGNED);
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
/// claim's **status** half assigns through github's **dedicated** `…/assignees`
/// POST (not the issue PATCH) — the vendor's divergent assignee signature. The
/// claim itself is the same `[afkd-claim]` marker comment both forges post, and a
/// rival marker interleaved into the thread must not read as feedback either.
#[test]
fn github_pr_review_claims_an_eligible_pr_and_runs_it() {
    let forge = github_forge(
        GITEA_OPEN_PR,
        &thread(&[HUMAN_COMMENT, LATE_RIVAL_MARKER, OUR_MARKER]),
        GITEA_WON_REREAD,
    );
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
        forge.saw_body("POST", "/issues/1/comments", "[afkd-claim] owner=bot"),
        "the eligible PR was claimed with a marker comment; captured={:?}",
        forge.captured()
    );
    assert!(
        forge.saw_body("POST", "/issues/1/assignees", "bot"),
        "and the status assign_me rode github's dedicated assignee POST"
    );
    assert!(
        forge.wait_saw(
            "DELETE",
            &format!("/repos/acme/widgets/issues/comments/{CLAIM_ID}"),
            Duration::from_secs(10)
        ),
        "the finished round released its claim marker; captured={:?}",
        forge.captured()
    );
}

/// gitlab: an eligible open MR (mine, with a human note newer than the bot's word)
/// is claimed with the same `[afkd-claim]` marker note the other two forges post —
/// here on gitlab's **item-scoped** `…/merge_requests/1/notes` path — and its
/// `on_trigger` body runs, with the status `assign_me` riding the numeric
/// `assignee_ids` `PUT`. The whole poll → notes-eligibility → claim → run → release
/// path over `/api/v4`. A rival marker sits in the thread throughout: it must not
/// read as feedback, and (being later in the order) must not take the MR either.
#[test]
fn gitlab_mr_review_claims_an_eligible_mr_and_runs_it() {
    let forge = gitlab_forge(
        GITLAB_OPEN_MR,
        &thread(&[
            GITLAB_HUMAN_NOTE,
            GITLAB_LATE_RIVAL_MARKER,
            GITLAB_OUR_MARKER,
        ]),
        GITLAB_ISSUE_UNASSIGNED,
    );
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
        forge.saw_body("POST", "/merge_requests/1/notes", "[afkd-claim] owner=bot"),
        "the eligible MR was claimed with a marker note; captured={:?}",
        forge.captured()
    );
    assert!(
        forge.saw_body("PUT", "/merge_requests/1", r#""assignee_ids":[1]"#),
        "and the status assign_me rode gitlab's numeric assignee_ids PUT"
    );
    assert!(
        forge.wait_saw(
            "DELETE",
            &format!("/merge_requests/1/notes/{CLAIM_ID}"),
            Duration::from_secs(10)
        ),
        "the finished round released its claim marker; captured={:?}",
        forge.captured()
    );
}

// --- Tests 4–8: shared, vendor-neutral decision logic (gitea loopback). ------

/// No eligible PR → no fire: an empty open-PR list never claims, so the marker
/// never appears and the service drains cleanly on interrupt. The forge is still
/// polled (the no-fire is the eligibility filter, not a dead loop).
#[test]
fn pr_review_no_eligible_pr_does_not_fire() {
    let forge = gitea_forge("[]", &eligible_thread(), GITEA_ISSUE_UNASSIGNED);
    let dir = dir_for_review(&forge, "", GUARDED_BODY, gitea_review_config);

    let out = expect_no_fire(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.saw("GET", "/repos/acme/widgets/pulls"),
        "the forge was still polled (the no-fire is the eligibility filter, not a dead loop)"
    );
}

/// An idle / already-handled PR (the bot's own comment is the newest, so
/// `feedback::has_new` is false) is filtered out **before any claim**: the forge
/// is polled, but no assignee/claim write is captured and no fire runs.
///
/// The review path has no claimed-label filter (that is the issue trigger's
/// "already claimed"); the only observably distinct claim-free skip is this idle
/// case, so it is what the card's `..._already_claimed_..` name maps onto here.
#[test]
fn pr_review_already_claimed_pr_is_skipped() {
    let forge = gitea_forge(
        GITEA_OPEN_PR,
        &thread(&[HUMAN_COMMENT, BOT_REPLIED, RIVAL_MARKER]),
        GITEA_ISSUE_UNASSIGNED,
    );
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

/// Claim lost → no fire, claim released: an eligible PR is claimed (the marker is
/// posted), but the re-read shows an **earlier, still-live rival marker**, so
/// `claim_issue` loses the race, deletes its own marker, and never fires.
///
/// **The window must not be vacuous.** The claim now takes ≥ 1 s (the settle),
/// which is longer than `expect_no_fire`'s 800 ms budget — so "the marker never
/// appeared" would pass for the wrong reason. This waits for the release
/// `DELETE …/issues/comments/<id>` — the positive evidence the claim ran and lost —
/// and only then asserts no fire.
#[test]
fn pr_review_lost_claim_releases_and_does_not_fire() {
    let forge = gitea_forge(
        GITEA_OPEN_PR,
        &thread(&[HUMAN_COMMENT, RIVAL_MARKER, OUR_MARKER]),
        GITEA_ISSUE_UNASSIGNED,
    );
    let dir = dir_for_review(
        &forge,
        r#"on_claim { assign_me }"#,
        GUARDED_BODY,
        gitea_review_config,
    );

    let child = spawn_headless(dir.path(), &[]);
    // Past the settle: the release only happens after the losing re-read.
    let released = forge.wait_saw(
        "DELETE",
        &format!("/repos/acme/widgets/issues/comments/{CLAIM_ID}"),
        Duration::from_secs(10),
    );
    let fired = dir.path().join(DONE).exists();
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        released,
        "the lost claim released its own marker; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!fired, "a lost claim never fires");
    assert!(
        forge.saw_body("POST", "/issues/1/comments", "[afkd-claim] owner=bot"),
        "the claim was attempted before losing"
    );
    // Nothing of the won path ran: no status label, no `on_claim` assignment.
    assert!(
        !forge.saw_body("POST", "/issues/1/labels", "afkd/claimed"),
        "a lost claim shows no status; captured={:?}",
        forge.captured()
    );
    assert!(!forge.saw("PATCH", "/issues/1"), "and assigns nobody");
}

/// Terminal lifecycle, clean run: a clean fire applies `on_done { close }`, captured
/// as a `PATCH` that sets the PR's issue state to `closed`. (Production review
/// services configure no `on_done` — a human's merge ends the loop — so this is a
/// test-only config choice purely to observe the clean-run terminal path.)
#[test]
fn pr_review_clean_run_applies_on_done() {
    let forge = gitea_forge(GITEA_OPEN_PR, &eligible_thread(), GITEA_ISSUE_UNASSIGNED);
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
    let forge = gitea_forge(GITEA_OPEN_PR, &eligible_thread(), GITEA_WON_REREAD);
    let dir = dir_for_review(
        &forge,
        r#"on_claim { assign_me } on_fail { unassign }"#,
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
    // A rival's claim marker sits in the thread too, newest of all: it must reach
    // neither the delta nor the brief.
    let brief_thread = thread(&[
        r#"{"id":1,"body":"stale, already addressed","user":{"login":"alice"},"updated_at":"2026-06-01T00:00:00Z"}"#,
        r#"{"id":2,"body":"shipping this now","user":{"login":"bot"},"updated_at":"2026-06-02T00:00:00Z"}"#,
        r#"{"id":4,"body":"disagree — the retry path already handles that 🙂","user":{"login":"álvaro"},"updated_at":"2026-06-04T00:00:00Z"}"#,
        r#"{"id":3,"body":"this breaks the retry path when the token expires:\n\n    GET /v1 401\n","user":{"login":"alice"},"updated_at":"2026-06-03T00:00:00Z"}"#,
        OUR_MARKER,
        LATE_RIVAL_MARKER,
    ]);
    let forge = gitea_forge(GITEA_OPEN_PR, &brief_thread, GITEA_ISSUE_UNASSIGNED);
    let dir = dir_for_review(
        &forge,
        r#"on_claim { assign_me }"#,
        r#"if run_cmd "test ! -f done.marker" { run_cmd "cp \"$AFKD_SCRATCH_DIR/task.md\" brief.txt"; run_cmd "touch done.marker" }"#,
        gitea_review_config,
    );

    let out = run_observing(dir.path(), "done.marker");
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    let brief = std::fs::read_to_string(dir.path().join("brief.txt")).expect("brief copied out");
    // The whole daemon → trigger → scratch → agent path: the brief the agent was handed
    // carries the untrusted-text frame, named for this PR's own thread.
    assert_eq!(
        brief,
        afkd_forge::brief::framed(
            "gitea",
            "pr",
            "acme/widgets#1",
            "Address review feedback on PR #1.\n\n## New feedback\n\
             \n**alice:** this breaks the retry path when the token expires:\
             \n\n    GET /v1 401\n\
             \n**álvaro:** disagree — the retry path already handles that 🙂\n"
        ),
        "each new comment is attributed to its author, oldest-first, bot excluded"
    );
}
