//! End-to-end **vendor-trigger** tests: Gitea, GitHub, and GitLab issue triggers
//! each driven through the whole `afkd` binary against a **loopback forge**
//! (`common::loopback`), with the trigger's client pointed at `127.0.0.1:PORT` and
//! `poll_interval` set to a tick, so the real poll → claim → move-on-start → run →
//! finish/fail loop runs with **no live network**. The observable side effect is a
//! step-written marker in the service root; the forge assertions read the loopback's
//! captured requests.
//!
//! Each vendor is binary-e2e-able because its trigger config carries a key the
//! spawned binary honours to point the constructed client at the loopback: gitea and
//! gitlab a `base_url`, github a `host` (`app/src/factories.rs`
//! `{gitea,gitlab,github}_issue_trigger_factory` build `Gitea::new(base_url, token)`
//! / `Gitlab::new(base_url, token)` / `Github::new(host, token)` — a non-`github.com`
//! host resolves to the GHES `…/api/v3` base). The one-layer-down parallels that
//! drive each trigger struct directly live in `crates/{gitea,gitlab,github}/tests/
//! forge_lifecycle.rs`. Trello is the only trigger left at integration level (see
//! `crates/trello/tests/`); its binary-e2e gap is recorded in
//! `docs/test-coverage-matrix.md` (its trigger config has no `base_url`).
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
/// `on_pick`/`on_done`/`on_fail` blocks and `on_trigger` body.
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

/// The claim re-read that shows the issue assigned to **us** (`bot`) with no rival:
/// `won_claim` decides the claim is **won**.
const WON_REREAD: &str = r#"{"number":1,"title":"Fix","body":"do it","state":"open","assignees":[{"login":"bot"}],"labels":[]}"#;
/// The claim re-read that shows the issue assigned to a **rival** (`rival`): the
/// claim is **lost** and released. The stateless router answers every re-read of
/// `GET /issues/1` with this body, so the poll re-read always reflects the rival.
const RIVAL_REREAD: &str = r#"{"number":1,"title":"Fix","body":"do it","state":"open","assignees":[{"login":"rival"}],"labels":[]}"#;

/// A loopback forge whose authenticated user is `bot`, that lists one open,
/// unclaimed, source-labelled issue #1, and answers the claim's re-read
/// (`GET /issues/1`) with `reread_body` — the sole knob that decides won vs lost.
/// `issue_list` is the JSON array returned by the poll (swap it for `[]` or an
/// already-claimed issue).
fn forge_reread(issue_list: &str, reread_body: &str) -> Loopback {
    Loopback::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .get("/api/v1/repos/acme/widgets/issues", issue_list)
        // The claim re-read: the caller decides whether it reflects us or a rival.
        .get("/api/v1/repos/acme/widgets/issues/1", reread_body)
        .get(
            "/api/v1/repos/acme/widgets/labels",
            r#"[{"id":1,"name":"afkd/claimed"}]"#,
        )
        .patch(
            "/api/v1/repos/acme/widgets/issues/1",
            r#"{"number":1,"title":"Fix","body":"do it","state":"open","assignees":[{"login":"bot"}],"labels":[]}"#,
        )
        .post("/api/v1/repos/acme/widgets/issues/1/labels", "[]")
        // The lost-race release: remove the claimed label by its resolved id (`1`).
        // The default `200 []` would serve this too; the explicit route documents intent.
        .delete("/api/v1/repos/acme/widgets/issues/1/labels/1", "{}")
        .start()
}

/// A loopback forge whose claim re-read shows us the winner (the happy-path default):
/// a thin wrapper over [`forge_reread`] with [`WON_REREAD`].
fn forge_with(issue_list: &str) -> Loopback {
    forge_reread(issue_list, WON_REREAD)
}

/// One eligible open issue (source label, no claimed label, unassigned).
const ELIGIBLE: &str = r#"[{"number":1,"title":"Fix","body":"do it","state":"open","labels":[{"id":9,"name":"afkd/ready"}],"assignees":[]}]"#;

/// The idempotent guarded body: only the first fire does work and touches the marker.
const GUARDED_BODY: &str = r#"if run_cmd "test ! -f done.marker" { run_cmd "echo fired > out.txt"; run_cmd "touch done.marker" }"#;

/// Spawn the service, watch for `marker` to stay **absent** through a bounded
/// window (proving no fire), then quit and assert a clean drain.
fn expect_no_fire(dir: &Path, marker: &str) -> std::process::Output {
    let (child, pty) = spawn_run(dir);
    let fired = wait_for(&dir.join(marker), Duration::from_millis(800));
    pty.write_all(b"q");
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
    let dir = dir_for_gitea(&forge, r#"on_pick { assign_me }"#, GUARDED_BODY);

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

/// Move-on-start: the `on_pick { label_add }` claim reflection posts the claimed
/// label to the issue before the steps run — observed as a captured `POST` to the
/// issue's labels endpoint, alongside the produced marker.
#[test]
fn gitea_on_pick_labels_the_issue_before_the_steps_run() {
    let forge = forge_with(ELIGIBLE);
    let dir = dir_for_gitea(
        &forge,
        r#"on_pick { assign_me; label_add "afkd/claimed" }"#,
        GUARDED_BODY,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.saw_body("POST", "/issues/1/labels", "afkd/claimed"),
        "on_pick added the claimed label to the issue"
    );
}

/// Finish: a clean run applies `on_done { close }`, captured as a `PATCH` that
/// sets the issue state to `closed`.
#[test]
fn gitea_clean_run_closes_the_issue_on_done() {
    let forge = forge_with(ELIGIBLE);
    let dir = dir_for_gitea(&forge, r#"on_done { close }"#, GUARDED_BODY);

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.wait_saw("PATCH", "/issues/1", Duration::from_secs(2)),
        "the issue was patched"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/1", "closed"),
        "on_done set the issue state to closed"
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
        r#"run_cmd "touch fired.marker"; run_cmd "false""#,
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

/// Claim lost → no fire, claim released: an eligible issue is claimed (assign + label),
/// but the claim re-read shows a **rival** assignee, so `claim_issue` loses the race,
/// releases the claim, and never fires. Driven through the real binary against the
/// loopback forge (`forge_reread(..., RIVAL_REREAD)`).
///
/// The lost path always runs the claim (`PATCH bot` + `POST afkd/claimed` + the re-read
/// `GET`) *before* deciding, so a PATCH to `/issues/1` is present, not absent — the
/// unique positive signature of a **lost** race is the release **`DELETE /issues/1/
/// labels/1`** (the claimed-label removal; no other lifecycle block emits it). A bare
/// `"assignees":[]` PATCH would *not* discriminate — the `on_fail { unassign }` test
/// above asserts that identical body. So this test pins: marker **absent** (a lost claim
/// returns `false`, so no `on_pick`/`on_trigger` runs) **and** the release DELETE seen
/// **and** the claim was attempted (PATCH `bot`) then re-read (GET) — proving it reached
/// and lost the race, not that nothing ran.
#[test]
fn gitea_lost_claim_releases_and_does_not_fire() {
    let forge = forge_reread(ELIGIBLE, RIVAL_REREAD);
    let dir = dir_for_gitea(&forge, r#"on_pick { assign_me }"#, GUARDED_BODY);

    // A lost claim never fires, so the guarded marker stays absent through the window.
    let out = expect_no_fire(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    // The positive lost-race discriminator: the claimed label is released by id.
    assert!(
        forge.wait_saw("DELETE", "/issues/1/labels/", Duration::from_secs(2)),
        "the lost claim released its claimed label (the DELETE by id)"
    );
    // It reached and lost the race: the claim PATCH (assigns `bot`) and the re-read fired.
    assert!(
        forge.saw_body("PATCH", "/issues/1", "bot"),
        "the claim was attempted (assigned the bot) before losing"
    );
    assert!(
        forge.saw("GET", "/issues/1"),
        "the claim re-read happened (the race was actually run)"
    );
}

// --- GitHub ----------------------------------------------------------------
//
// The github factory builds `Github::new(cfg.host, token)`; a non-`github.com`
// host (our loopback) resolves to the GHES `…/api/v3` base, so every path hangs
// off `/api/v3`. Claim is an **additive assignee** (`POST …/assignees`), release
// a `DELETE …/assignees`; labels are `afkd/ready` (source) / `afkd/claimed`.

/// The base config for a github-triggered service rooted at `dir`, pointing the
/// factory's client at the loopback `forge` via the `host` key.
fn github_config(dir: &Path, forge: &Loopback, lifecycle: &str, on_trigger: &str) -> String {
    format!(
        r#"
        service worker {{
          root "{root}"
          trigger github {{
            host "{base}"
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

/// A controlled `$HOME`/root tempdir seeded with a github-triggered config built
/// from its own path (so the marker lands in the service root).
fn dir_for_github(forge: &Loopback, lifecycle: &str, on_trigger: &str) -> tempfile::TempDir {
    let dir = dir_with_config("placeholder");
    std::fs::write(
        dir.path().join(".afkd").join("afkd.conf"),
        github_config(dir.path(), forge, lifecycle, on_trigger),
    )
    .expect("write github config");
    dir
}

/// One eligible open issue (source label, no claimed label, unassigned).
const GH_ELIGIBLE: &str = r#"[{"number":1,"title":"Fix","body":"do it","state":"open","labels":[{"name":"afkd/ready"}],"assignees":[]}]"#;
/// The claim re-read that shows the issue assigned to **us** (`bot`): the claim is **won**.
const GH_WON_REREAD: &str = r#"{"number":1,"title":"Fix","body":"do it","state":"open","labels":[],"assignees":[{"login":"bot"}]}"#;
/// The claim re-read that shows a **rival** assignee: the claim is **lost** and released.
const GH_RIVAL_REREAD: &str = r#"{"number":1,"title":"Fix","body":"do it","state":"open","labels":[],"assignees":[{"login":"rival"}]}"#;

/// A github loopback forge whose authenticated user is `bot`, listing one open,
/// unclaimed, source-labelled issue #1, and answering the claim's re-read
/// (`GET …/issues/1`) with `reread_body` — the sole knob that decides won vs lost.
fn github_forge_reread(issue_list: &str, reread_body: &str) -> Loopback {
    Loopback::builder()
        .get("/api/v3/user", r#"{"login":"bot"}"#)
        .get("/api/v3/repos/acme/widgets/issues", issue_list)
        .get("/api/v3/repos/acme/widgets/issues/1", reread_body)
        // The additive-assignee claim, and its lost-race release.
        .post("/api/v3/repos/acme/widgets/issues/1/assignees", "{}")
        .delete("/api/v3/repos/acme/widgets/issues/1/assignees", "{}")
        .post("/api/v3/repos/acme/widgets/issues/1/labels", "[]")
        .patch("/api/v3/repos/acme/widgets/issues/1", "{}")
        // The claimed-label `DELETE …/labels/<name>` release rides the default.
        .default_body("{}")
        .start()
}

/// A github loopback forge whose claim re-read shows us the winner (happy path).
fn github_forge_with(issue_list: &str) -> Loopback {
    github_forge_reread(issue_list, GH_WON_REREAD)
}

/// Poll → claim: an eligible github issue is claimed (additive assignee `POST` on
/// its index carrying the bot) and its `on_trigger` body runs, producing the
/// marker — all through the real binary against the loopback forge. The `/api/v3`
/// prefix on the poll proves the GHES host resolution.
#[test]
fn github_poll_claims_an_eligible_issue_and_runs_it() {
    let forge = github_forge_with(GH_ELIGIBLE);
    let dir = dir_for_github(&forge, r#"on_pick { assign_me }"#, GUARDED_BODY);

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "out.txt"), "fired");
    assert!(
        forge.saw("GET", "/api/v3/repos/acme/widgets/issues"),
        "the forge was polled under the GHES /api/v3 base"
    );
    assert!(
        forge.saw_body("POST", "/issues/1/assignees", "bot"),
        "the eligible issue was claimed by adding the bot as assignee"
    );
}

/// Claim lost → no fire, claim released: an eligible github issue is claimed
/// (`POST …/assignees`), but the claim re-read shows a **rival** assignee, so
/// `claim_issue` loses the race, releases the claim (`DELETE …/assignees`, a
/// method+path unique to the lost path), and never fires.
#[test]
fn github_lost_claim_releases_and_does_not_fire() {
    let forge = github_forge_reread(GH_ELIGIBLE, GH_RIVAL_REREAD);
    let dir = dir_for_github(&forge, r#"on_pick { assign_me }"#, GUARDED_BODY);

    // A lost claim never fires, so the guarded marker stays absent through the window.
    let out = expect_no_fire(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    // The positive lost-race discriminator: the assignee is released via DELETE.
    assert!(
        forge.wait_saw("DELETE", "/issues/1/assignees", Duration::from_secs(2)),
        "the lost claim released its assignee (the DELETE …/assignees)"
    );
    // It reached and lost the race: the claim POST and the re-read fired.
    assert!(
        forge.saw_body("POST", "/issues/1/assignees", "bot"),
        "the claim was attempted (added the bot) before losing"
    );
    assert!(
        forge.saw("GET", "/issues/1"),
        "the claim re-read happened (the race was actually run)"
    );
}

// --- GitLab ----------------------------------------------------------------
//
// The gitlab factory builds `Gitlab::new(cfg.base_url, token)`; paths hang off
// `/api/v4/` with the project **percent-encoded** (`acme/widgets` →
// `acme%2Fwidgets`). The user lookup returns a numeric **id**; the whole
// lifecycle (assign / add_labels / remove_labels / state_event / release) lands on
// a single **`PUT …/issues/1`**, discriminated by body. Labels are `afkd::ready` /
// `afkd::claimed`; eligibility state is `"opened"`.

/// The base config for a gitlab-triggered service rooted at `dir`, pointing the
/// factory's client at the loopback `forge` via the `base_url` key.
fn gitlab_config(dir: &Path, forge: &Loopback, lifecycle: &str, on_trigger: &str) -> String {
    format!(
        r#"
        service worker {{
          root "{root}"
          trigger gitlab {{
            base_url "{base}"
            project "acme/widgets"
            token "PAT"
            source_label "afkd::ready"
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

/// A controlled `$HOME`/root tempdir seeded with a gitlab-triggered config built
/// from its own path (so the marker lands in the service root).
fn dir_for_gitlab(forge: &Loopback, lifecycle: &str, on_trigger: &str) -> tempfile::TempDir {
    let dir = dir_with_config("placeholder");
    std::fs::write(
        dir.path().join(".afkd").join("afkd.conf"),
        gitlab_config(dir.path(), forge, lifecycle, on_trigger),
    )
    .expect("write gitlab config");
    dir
}

/// One eligible opened issue (source label, no claimed label, unassigned).
const GL_ELIGIBLE: &str = r#"[{"iid":1,"title":"Fix","description":"do it","state":"opened","labels":["afkd::ready"],"assignees":[]}]"#;
/// The claim re-read that shows the issue assigned to **us** (id 7): the claim is **won**.
const GL_WON_REREAD: &str = r#"{"iid":1,"title":"Fix","description":"do it","state":"opened","labels":[],"assignees":[{"id":7,"username":"bot"}]}"#;
/// The claim re-read that shows a **rival** assignee (id 99): the claim is **lost** and released.
const GL_RIVAL_REREAD: &str = r#"{"iid":1,"title":"Fix","description":"do it","state":"opened","labels":[],"assignees":[{"id":99,"username":"rival"}]}"#;

/// A gitlab loopback forge whose authenticated user has id `7`, listing one opened,
/// unclaimed, source-labelled issue #1, and answering the claim's re-read
/// (`GET …/issues/1`) with `reread_body` — the sole knob that decides won vs lost.
/// The whole single-`PUT` lifecycle (assign / add_labels / remove_labels /
/// state_event / release) lands on `PUT …/issues/1`.
fn gitlab_forge_reread(issue_list: &str, reread_body: &str) -> Loopback {
    Loopback::builder()
        .get("/api/v4/user", r#"{"id":7,"username":"bot"}"#)
        .get("/api/v4/projects/acme%2Fwidgets/issues", issue_list)
        .get("/api/v4/projects/acme%2Fwidgets/issues/1", reread_body)
        .put("/api/v4/projects/acme%2Fwidgets/issues/1", "{}")
        .start()
}

/// A gitlab loopback forge whose claim re-read shows us the winner (happy path).
fn gitlab_forge_with(issue_list: &str) -> Loopback {
    gitlab_forge_reread(issue_list, GL_WON_REREAD)
}

/// Poll until [`Loopback::saw_body`] holds for `(method, path, body)` or `budget`
/// elapses. GitLab's lost-race release reuses the same `PUT …/issues/1` path as the
/// claim, differing only in **body** (`"assignee_ids":[]` vs `[7]`), so `wait_saw`
/// (which ignores the body) cannot discriminate it — this body-aware wait can.
/// Kept test-local (the interp scopes harness changes out); it loops `saw_body`
/// exactly as `wait_saw` loops `saw`.
fn wait_saw_body(forge: &Loopback, method: &str, path: &str, body: &str, budget: Duration) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        if forge.saw_body(method, path, body) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Poll → claim: an eligible gitlab issue is claimed (id-based `PUT …/issues/1`
/// carrying `"assignee_ids":[7]`) and its `on_trigger` body runs, producing the
/// marker — all through the real binary against the loopback forge. The poll hits
/// the percent-encoded project path.
#[test]
fn gitlab_poll_claims_an_eligible_issue_and_runs_it() {
    let forge = gitlab_forge_with(GL_ELIGIBLE);
    let dir = dir_for_gitlab(&forge, r#"on_pick { assign_me }"#, GUARDED_BODY);

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "out.txt"), "fired");
    assert!(
        forge.saw("GET", "/api/v4/projects/acme%2Fwidgets/issues"),
        "the forge was polled on the encoded project path"
    );
    assert!(
        forge.saw_body("PUT", "/issues/1", r#""assignee_ids":[7]"#),
        "the eligible issue was claimed by assigning our id"
    );
}

/// Claim lost → no fire, claim released: an eligible gitlab issue is claimed
/// (`PUT "assignee_ids":[7]`), but the claim re-read shows a **rival** assignee, so
/// `claim_issue` loses the race, releases the claim (`PUT "assignee_ids":[]`), and
/// never fires. The release reuses the claim's path, so it is discriminated by body
/// via [`wait_saw_body`] — `"assignee_ids":[]` is substring-distinct from `[7]`.
#[test]
fn gitlab_lost_claim_releases_and_does_not_fire() {
    let forge = gitlab_forge_reread(GL_ELIGIBLE, GL_RIVAL_REREAD);
    let dir = dir_for_gitlab(&forge, r#"on_pick { assign_me }"#, GUARDED_BODY);

    // A lost claim never fires, so the guarded marker stays absent through the window.
    let out = expect_no_fire(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    // The positive lost-race discriminator: the assignment is released (assignee_ids:[]).
    assert!(
        wait_saw_body(
            &forge,
            "PUT",
            "/issues/1",
            r#""assignee_ids":[]"#,
            Duration::from_secs(2),
        ),
        "the lost claim released its assignment (the PUT clearing assignee_ids)"
    );
    // It reached and lost the race: the claim PUT and the re-read fired.
    assert!(
        forge.saw_body("PUT", "/issues/1", r#""assignee_ids":[7]"#),
        "the claim was attempted (assigned our id) before losing"
    );
    assert!(
        forge.saw("GET", "/issues/1"),
        "the claim re-read happened (the race was actually run)"
    );
}
