//! End-to-end **vendor-trigger** tests: a Gitea issue trigger driven through the
//! whole `afkd` binary against a **loopback forge** (`common::loopback`), with the
//! trigger's `base_url` pointed at `127.0.0.1:PORT` and `poll_interval` set to a
//! tick, so the real poll → claim → move-on-start → run → finish/fail loop runs
//! with **no live network**. The observable side effect is a step-written marker
//! in the service root; the forge assertions read the loopback's captured requests.
//!
//! Gitea is the loopback forge here because its trigger config carries a `base_url`
//! the spawned binary honours (`app/src/lib.rs` `gitea_issue_trigger_factory`
//! builds `Gitea::new(base_url, token)`); the parallel GitLab/GitHub paths and the
//! Trello board seam are covered at the integration level (see
//! `crates/{gitlab,github,trello}/tests/`), and Trello's binary-e2e gap is recorded
//! in `docs/test-coverage-matrix.md` (its trigger config has no `base_url`).
//!
//! These reuse the sentinel-guard + `wait_or_kill` idioms from `common`, so the
//! observable artifact is invariant to how many times the interval polls.

mod common;

use std::path::Path;
use std::time::Duration;

use common::loopback::Loopback;
use common::*;

/// The base config for a gitea-triggered service rooted at `dir`, polling the
/// loopback `forge` every 100 ms for `afkd/ready` issues, with the given
/// `on_start`/`on_finish`/`on_fail` blocks and `on_trigger` body.
fn gitea_config(dir: &Path, forge: &Loopback, lifecycle: &str, on_trigger: &str) -> String {
    format!(
        r#"
        service worker {{
          root "{root}"
          trigger gitea {{
            base_url "{base}"
            repo "acme/widgets"
            token "PAT"
            source_label "afkd/ready"
            poll_interval 100ms
            {lifecycle}
          }}
          on_trigger {{ {on_trigger} }}
        }}
        "#,
        root = dir.display(),
        base = forge.base_url(),
    )
}

/// A controlled `$HOME`/root tempdir seeded with a gitea-triggered config built
/// from its own path (so the marker lands in the service root).
fn dir_for_gitea(forge: &Loopback, lifecycle: &str, on_trigger: &str) -> tempfile::TempDir {
    let dir = dir_with_config("placeholder");
    std::fs::write(
        dir.path().join(".afkd").join("afkd.conf"),
        gitea_config(dir.path(), forge, lifecycle, on_trigger),
    )
    .expect("write gitea config");
    dir
}

/// A loopback forge whose authenticated user is `bot`, that lists one open,
/// unclaimed, source-labelled issue #1, and answers the claim's re-read with the
/// issue assigned to `bot` (so the claim is won). `issue_list` is the JSON array
/// returned by the poll (swap it for `[]` or an already-claimed issue).
fn forge_with(issue_list: &str) -> Loopback {
    Loopback::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .get("/api/v1/repos/acme/widgets/issues", issue_list)
        // The claim re-read: assigned to us, no rival → the claim is won.
        .get(
            "/api/v1/repos/acme/widgets/issues/1",
            r#"{"number":1,"title":"Fix","body":"do it","state":"open","assignees":[{"login":"bot"}],"labels":[]}"#,
        )
        .get(
            "/api/v1/repos/acme/widgets/labels",
            r#"[{"id":1,"name":"afkd/claimed"}]"#,
        )
        .patch(
            "/api/v1/repos/acme/widgets/issues/1",
            r#"{"number":1,"title":"Fix","body":"do it","state":"open","assignees":[{"login":"bot"}],"labels":[]}"#,
        )
        .post("/api/v1/repos/acme/widgets/issues/1/labels", "[]")
        .start()
}

/// One eligible open issue (source label, no claimed label, unassigned).
const ELIGIBLE: &str = r#"[{"number":1,"title":"Fix","body":"do it","state":"open","labels":[{"id":9,"name":"afkd/ready"}],"assignees":[]}]"#;

/// The idempotent guarded body: only the first fire does work and touches the marker.
const GUARDED_BODY: &str = r#"if run_cmd "test ! -f done.marker" { run_cmd "echo fired > out.txt" run_cmd "touch done.marker" }"#;

/// Spawn the service, watch for `marker` to stay **absent** through a bounded
/// window (proving no fire), then interrupt and assert a clean drain.
fn expect_no_fire(dir: &Path, marker: &str) -> std::process::Output {
    let child = spawn_run(dir);
    let fired = wait_for(&dir.join(marker), Duration::from_millis(800));
    interrupt(child.id());
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        !fired,
        "the service fired when it should not have; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// Poll → claim: an eligible issue is claimed (assignee `PATCH` on its index) and
/// its `on_trigger` body runs, producing the marker — all through the real binary
/// against the loopback forge.
#[test]
fn gitea_poll_claims_an_eligible_issue_and_runs_it() {
    let forge = forge_with(ELIGIBLE);
    let dir = dir_for_gitea(&forge, r#"on_start { assign_me }"#, GUARDED_BODY);

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "out.txt"), "fired");
    assert!(
        forge.saw("GET", "/repos/acme/widgets/issues"),
        "the forge was polled for issues"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/1", "bot"),
        "the eligible issue was claimed by assigning the bot"
    );
}

/// Move-on-start: the `on_start { label_add }` claim reflection posts the claimed
/// label to the issue before the steps run — observed as a captured `POST` to the
/// issue's labels endpoint, alongside the produced marker.
#[test]
fn gitea_on_start_labels_the_issue_before_the_steps_run() {
    let forge = forge_with(ELIGIBLE);
    let dir = dir_for_gitea(
        &forge,
        r#"on_start { assign_me; label_add "afkd/claimed" }"#,
        GUARDED_BODY,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.saw_body("POST", "/issues/1/labels", "afkd/claimed"),
        "on_start added the claimed label to the issue"
    );
}

/// Finish: a clean run applies `on_finish { close }`, captured as a `PATCH` that
/// sets the issue state to `closed`.
#[test]
fn gitea_clean_run_closes_the_issue_on_finish() {
    let forge = forge_with(ELIGIBLE);
    let dir = dir_for_gitea(&forge, r#"on_finish { close }"#, GUARDED_BODY);

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.wait_saw("PATCH", "/issues/1", Duration::from_secs(2)),
        "the issue was patched"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/1", "closed"),
        "on_finish set the issue state to closed"
    );
}

/// Fail: a faulting `on_trigger` (a `run_cmd "false"` after a sentinel touch)
/// drives `on_fail { unassign }`, captured as a `PATCH` clearing the assignees
/// (`"assignees":[]`) — distinct from the claim's `PATCH` (which assigns `bot`).
#[test]
fn gitea_faulting_run_applies_on_fail_unassign() {
    let forge = forge_with(ELIGIBLE);
    let dir = dir_for_gitea(
        &forge,
        r#"on_fail { unassign }"#,
        r#"run_cmd "touch fired.marker" run_cmd "false""#,
    );

    // `fired.marker` is touched before the faulting step, so once it appears the
    // fire has reached the fault and on_fail has run at least once.
    let out = run_observing(dir.path(), "fired.marker");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.wait_saw("PATCH", "/issues/1", Duration::from_secs(2)),
        "the issue was patched"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/1", r#""assignees":[]"#),
        "on_fail cleared the assignees"
    );
}

/// No eligible issue → no fire: an empty poll list never claims, so the marker
/// never appears and the service drains cleanly on interrupt.
#[test]
fn gitea_no_eligible_issue_does_not_fire() {
    let forge = forge_with("[]");
    let dir = dir_for_gitea(&forge, "", GUARDED_BODY);

    let out = expect_no_fire(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.saw("GET", "/repos/acme/widgets/issues"),
        "the forge was still polled (the no-fire is the eligibility filter, not a dead loop)"
    );
}

/// An already-claimed issue (it carries `afkd/claimed`) is filtered out by the
/// eligibility guard: the forge is polled, but nothing is claimed and no fire runs.
#[test]
fn gitea_already_claimed_issue_is_skipped() {
    let claimed = r#"[{"number":1,"title":"Fix","body":"do it","state":"open","labels":[{"id":9,"name":"afkd/ready"},{"id":1,"name":"afkd/claimed"}],"assignees":[{"login":"someone"}]}]"#;
    let forge = forge_with(claimed);
    let dir = dir_for_gitea(&forge, "", GUARDED_BODY);

    let out = expect_no_fire(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.saw("GET", "/repos/acme/widgets/issues"),
        "the forge was polled; the claimed issue was skipped by the eligibility filter"
    );
    assert!(
        !forge.saw("PATCH", "/issues/1"),
        "an already-claimed issue is never claimed again"
    );
}
