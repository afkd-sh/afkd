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
//! forge_lifecycle.rs`. Trello now carries the same seam: its trigger config takes a
//! `base_url` (the factory builds `TrelloClient::with_base(cfg.base_url, …)`), so it
//! is binary-e2e'd here alongside the forges — no trigger is left at integration-only
//! level for the binary-e2e gap (`MockBoard` remains its unit-level seam).
//!
//! These reuse the sentinel-guard + `wait_or_kill` idioms from `common`, so the
//! observable artifact is invariant to how many times the interval polls.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::loopback::Loopback;
use common::*;

/// The base config for a gitea-triggered service rooted at `dir`, polling the
/// loopback `forge` every 100 ms for `afkd/ready` issues, with the given
/// `on_claim`/`on_done`/`on_fail` blocks and `on_trigger` body.
fn gitea_config(dir: &Path, forge: &Loopback, lifecycle: &str, on_trigger: &str) -> String {
    format!(
        r#"
        service worker {{
          work_dir "{root}"
          trigger gitea {{
            base_url "{base}"
            repo "acme/widgets"
            token "PAT"
            source_label "afkd/ready"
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

/// A controlled `$HOME`/root tempdir seeded with a gitea-triggered config built
/// from its own path (so the marker lands in the service root).
/// Seed the claim journal a *previous*, crashed run would have left, at the path the daemon
/// reads it from: `<state dir>/claims.json` (ADR-0059/0075 — a machine-rewritten state file,
/// not a config one, so it does **not** sit beside `afkd.conf`).
fn seed_claim_journal(home: &std::path::Path, body: &str) {
    let state = state_dir(home);
    std::fs::create_dir_all(&state).expect("mk the state dir");
    std::fs::write(state.join("claims.json"), body).expect("seed the claim journal");
}

fn dir_for_gitea(forge: &Loopback, lifecycle: &str, on_trigger: &str) -> tempfile::TempDir {
    let dir = dir_with_config("placeholder");
    std::fs::write(
        main_conf(dir.path()),
        gitea_config(dir.path(), forge, lifecycle, on_trigger),
    )
    .expect("write gitea config");
    dir
}

/// The issue as `assign_me` reads it before writing: nobody assigned, so the union
/// really does `PATCH`. The claim itself no longer reads or writes the issue at all.
const ISSUE_UNASSIGNED: &str =
    r#"{"number":1,"title":"Fix","body":"do it","state":"open","assignees":[],"labels":[]}"#;
/// The same issue once afkd is assigned — what `unassign` (and the park) read.
/// The loopback is a stateless router, so each test picks the one its moment sees.
const ISSUE_ASSIGNED: &str = r#"{"number":1,"title":"Fix","body":"do it","state":"open","assignees":[{"login":"bot"}],"labels":[]}"#;

/// The id the claim's `POST …/comments` hands back — so the id the re-read must
/// carry our marker under, and the one the release `DELETE`s.
const CLAIM_ID: u64 = 6744;
/// Our own claim marker, as the `POST` answers it and as the re-read carries it.
/// **The stamps are the fixture:** an omitted `created_at` decodes as the epoch, so
/// the marker would read as aged out; and the re-read must hold our marker under
/// the id the `POST` returned or `won_claim` cannot find us and every claim is lost.
const OUR_MARKER: &str = r#"{"id":6744,"body":"[afkd-claim] owner=bot","user":{"login":"bot"},
     "created_at":"2026-07-20T09:06:00Z","updated_at":"2026-07-20T09:06:00Z"}"#;
/// A rival's marker, posted a minute before ours — live (well inside the 1 h claim
/// lifetime) and strictly earlier in the `(created_at, id)` order, so we lose.
const RIVAL_MARKER: &str = r#"{"id":6700,"body":"[afkd-claim] owner=other-bot","user":{"login":"other-bot"},
     "created_at":"2026-07-20T09:05:00Z","updated_at":"2026-07-20T09:05:00Z"}"#;

/// A `GET …/comments` body from the comment objects `items`, in order.
fn comment_thread(items: &[&str]) -> String {
    format!("[{}]", items.join(","))
}

/// A loopback forge whose authenticated user is `bot`, that lists one open,
/// unclaimed, source-labelled issue #1, and answers the claim's marker `POST` and
/// its re-read (`GET /issues/1/comments`) — the latter being the sole knob that
/// decides won vs lost. `issue_list` is the JSON array returned by the poll (swap
/// it for `[]` or an already-claimed issue); `issue` is what the single-issue read
/// the assignee verbs make answers.
fn forge_gitea(issue_list: &str, comments: &str, issue: &str) -> Loopback {
    Loopback::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .get("/api/v1/repos/acme/widgets/issues", issue_list)
        // Read by `assign_me`/`unassign` only — the claim is a marker now.
        .get("/api/v1/repos/acme/widgets/issues/1", issue)
        // The claim: post the marker (answered with the created comment, whose id
        // the claim recognises itself by), then re-read the log it decides from.
        .post("/api/v1/repos/acme/widgets/issues/1/comments", OUR_MARKER)
        .get("/api/v1/repos/acme/widgets/issues/1/comments", comments)
        // The marker release — a lost race, an abandoned claim, or the run end.
        // Repo-scoped, per Gitea's own path shape.
        .delete(
            &format!("/api/v1/repos/acme/widgets/issues/comments/{CLAIM_ID}"),
            "{}",
        )
        .get(
            "/api/v1/repos/acme/widgets/labels",
            // Both afkd-managed labels, defined and plain: the claim path ensures
            // the repository defines them (creating what is missing, refusing an
            // `exclusive` one) before it claims.
            r#"[{"id":1,"name":"afkd/claimed","exclusive":false},
                {"id":2,"name":"afkd/awaiting-reply","exclusive":false}]"#,
        )
        .patch("/api/v1/repos/acme/widgets/issues/1", ISSUE_ASSIGNED)
        .post(
            "/api/v1/repos/acme/widgets/issues/1/labels",
            // A label POST answers the issue's RESULTING label list, which is
            // the only proof the label landed — Gitea drops a name the repo does
            // not define and still answers success. Both managed names are here,
            // so the claim's gate and the park's marker each verify.
            r#"[{"id":9,"name":"afkd/ready"},{"id":1,"name":"afkd/claimed"},
                {"id":2,"name":"afkd/awaiting-reply"}]"#,
        )
        // The claimed-label removal by its resolved id (`1`). The default `200 []`
        // would serve this too; the explicit route documents intent.
        .delete("/api/v1/repos/acme/widgets/issues/1/labels/1", "{}")
        .start()
}

/// A loopback forge whose claim re-read holds our marker alone, so the claim is
/// **won** (the happy-path default), with the issue not yet assigned.
fn forge_with(issue_list: &str) -> Loopback {
    forge_gitea(issue_list, &comment_thread(&[OUR_MARKER]), ISSUE_UNASSIGNED)
}

/// One eligible open issue (source label, no claimed label, unassigned).
const ELIGIBLE: &str = r#"[{"number":1,"title":"Fix","body":"do it","state":"open","labels":[{"id":9,"name":"afkd/ready"}],"assignees":[]}]"#;

/// The idempotent guarded body: only the first fire does work and touches the marker.
const GUARDED_BODY: &str = r#"if run_cmd "test ! -f done.marker" { run_cmd "echo fired > out.txt"; run_cmd "touch done.marker" }"#;

/// Spawn the service, watch for `marker` to stay **absent** through a bounded
/// window (proving no fire), then drain on `SIGINT` and assert a clean shutdown.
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

/// Poll → claim: an eligible issue is claimed (assignee `PATCH` on its index) and
/// its `on_trigger` body runs, producing the marker — all through the real binary
/// against the loopback forge.
#[test]
fn gitea_poll_claims_an_eligible_issue_and_runs_it() {
    let forge = forge_with(ELIGIBLE);
    let dir = dir_for_gitea(&forge, r#"on_claim { assign_me }"#, GUARDED_BODY);

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "out.txt"), "fired");
    assert!(
        forge.saw("GET", "/repos/acme/widgets/issues"),
        "the forge was polled for issues"
    );
    assert!(
        forge.saw_body("POST", "/issues/1/comments", "[afkd-claim] owner=bot"),
        "the eligible issue was claimed with a marker comment; captured={:?}",
        forge.captured()
    );
    assert!(
        forge.saw("GET", "/issues/1/comments"),
        "the claim re-read the comment log it decides from"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/1", "bot"),
        "and the on_claim assign_me showed the status"
    );
}

/// ADR-0059 — the stale-claim reaper, end-to-end through the headless binary. A
/// previous run's crash left issue #7 claimed (a journal entry a prior run persisted at
/// `~/.local/state/afkd/claims.json`); on startup the daemon reads that journal — its frozen
/// crash-victim set — then the gitea trigger releases the claim on the forge (remove
/// `afkd/claimed` by id + **delete the stranded claim marker**, whose id the journal key
/// carries) so it is retried. The poll returns no *new* eligible issue, so the ONLY forge
/// writes are the reap's. Seeding a persisted journal and reading it back cleared proves
/// the reaper end-to-end through the real binary.
#[test]
fn gitea_reaps_a_crashed_runs_stale_claim_on_startup() {
    // The forge: bot user, an empty eligible list (nothing new to claim), the claimed
    // label id for the release, and the release routes for issue #7 — the label by id
    // and the marker by the id the journal key names.
    let forge = Loopback::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .get("/api/v1/repos/acme/widgets/issues", "[]")
        .get(
            "/api/v1/repos/acme/widgets/labels",
            // Both afkd-managed labels, defined and plain: the claim path ensures
            // the repository defines them (creating what is missing, refusing an
            // `exclusive` one) before it claims.
            r#"[{"id":1,"name":"afkd/claimed","exclusive":false},
                {"id":2,"name":"afkd/awaiting-reply","exclusive":false}]"#,
        )
        .delete("/api/v1/repos/acme/widgets/issues/7/labels/1", "{}")
        .delete("/api/v1/repos/acme/widgets/issues/comments/4242", "{}")
        .start();
    let dir = dir_for_gitea(&forge, "", GUARDED_BODY);

    // Seed the persisted journal a previous run left: the service `worker` was mid-fire on
    // `acme/widgets#7`, holding claim marker `4242`, when it crashed. The daemon loads
    // `claims.json` on start and freezes its entries as the crash-victim set, so the
    // reaper reads this claim.
    seed_claim_journal(dir.path(), r#"{"worker":["acme/widgets#7#4242"]}"#);

    // Headless (the reaper only installs on the run path); the reap fires on the first
    // poll. Wait for the release request, then drain.
    let child = spawn_headless(dir.path(), &[]);
    let released = forge.wait_saw(
        "DELETE",
        "/repos/acme/widgets/issues/comments/4242",
        Duration::from_secs(10),
    );
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        released,
        "the crashed run's claim marker must be deleted on startup; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        forge.saw("DELETE", "/repos/acme/widgets/issues/7/labels/1"),
        "the reap also drops the claimed status label, by id"
    );
    assert!(
        !forge.saw("PATCH", "/issues/7"),
        "and touches no assignee it did not set; captured={:?}",
        forge.captured()
    );
    // The journal entry is cleared after the release (so it is not reaped again). Read back
    // `claims.json` — the daemon rewrote the persisted journal once the claim was released.
    let journal =
        std::fs::read_to_string(state_dir(dir.path()).join("claims.json")).unwrap_or_default();
    assert!(
        !journal.contains("widgets#7"),
        "the reaped claim is cleared from the journal: {journal}"
    );
}

/// No migration: a state directory holding the pre-rename `afkd.*` files is left
/// **untouched** on start — the daemon does not know the old names exist. It creates its
/// own de-stuttered `lock` / `status.json` / `claims.json` beside them (proven through a
/// real claim, which materialises `claims.json`), and the `afkd.*` files keep their
/// original bytes. This is the direct witness that `run_headless` renames or unlinks
/// nothing at start (the migration was the only such touch, now gone).
///
/// The set includes `afkd.sock`, the socket's pre-ADR-0075 leaf: the daemon binds `sock`
/// beside it and never touches the stale name. (A stale file at the leaf it *does* bind
/// is unlinked and rebound by `SocketHost::start` — correct under ADR-0069, and not a
/// migration — which is why the sentinel is the old name, not the new one.)
#[test]
fn legacy_afkd_prefixed_state_files_are_left_untouched_on_start() {
    let forge = forge_with(ELIGIBLE);
    let dir = dir_for_gitea(&forge, r#"on_claim { assign_me }"#, GUARDED_BODY);

    // Seed the pre-rename names (each current name carrying the redundant `afkd.` prefix)
    // in afkd's state directory with distinctive sentinel bytes. If any migration survived
    // it would rename/unlink one of these; a fresh start must leave them all be.
    let state = state_dir(dir.path());
    std::fs::create_dir_all(&state).expect("mk the state dir");
    // `sock` rides along in the legacy set (it is the socket's pre-ADR-0075 leaf) but not
    // in the persistent set below: a clean drain unlinks the socket it actually bound.
    let persistent = ["lock", "status.json", "claims.json"];
    let legacy: Vec<(String, String)> = persistent
        .iter()
        .chain(["sock"].iter())
        .map(|name| (format!("afkd.{name}"), format!("LEGACY-{name}")))
        .collect();
    for (name, sentinel) in &legacy {
        std::fs::write(state.join(name), sentinel).expect("seed a legacy state file");
    }

    // Run: wait for the daemon to bind its own control socket while live, then for the
    // claim's marker — the claim's `flush` is what materialises the new `claims.json`.
    let child = spawn_headless(dir.path(), &[]);
    let bound = wait_for(&socket_path(dir.path()), Duration::from_secs(10));
    let fired = wait_for(&dir.path().join("out.txt"), Duration::from_secs(10));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        bound,
        "the daemon must create its own `<state dir>/sock`; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        fired,
        "the eligible issue must be claimed and run; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The three pre-rename files survive verbatim — afkd deleted or renamed nothing.
    for (name, sentinel) in &legacy {
        assert_eq!(
            &std::fs::read_to_string(state.join(name)).unwrap_or_default(),
            sentinel,
            "the pre-rename `{name}` must be left byte-for-byte untouched"
        );
    }
    // ...and the daemon built its own de-stuttered family beside them.
    for name in persistent {
        assert!(
            state.join(name).exists(),
            "the daemon must create its own `{name}` beside the legacy files"
        );
    }
}

/// The **vendor** half of ADR-0050 §4 (as amended): a `CallerPrepared` trigger's
/// per-attempt `RunFileLog` finds a tee on the real run path too, so a claimed issue's
/// attempt leaves a stamped `run.log` inside its attempt dir under
/// `<state dir>/runs/worker/`. The keyless `PerRunSubdir` family is covered by
/// `e2e_run`; both consumer families short-circuited on `run_log: None` before the tee
/// was minted interactively, so both need an end-to-end witness. This service roots at
/// an **absolute** `root`, the other spelling of the log's anchor. The tee rides the
/// headless run path now, so this observes through the keyless [`run_observing`].
#[test]
fn gitea_run_writes_a_per_attempt_file_log() {
    let forge = forge_with(ELIGIBLE);
    let dir = dir_for_gitea(&forge, r#"on_claim { assign_me }"#, GUARDED_BODY);

    let out = run_observing(dir.path(), DONE);
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    let logs = run_logs(dir.path(), "worker");
    assert!(
        !logs.is_empty(),
        "the claimed attempt left no `run.log` under `<state dir>/runs/worker/`"
    );
    // Existential, never positional: the trigger keeps polling, so a later attempt may
    // have minted a run dir of its own (its guarded body does no work) or be mid-write,
    // and the collision-suffixed names do not sort chronologically.
    let transcripts: Vec<(&PathBuf, String)> = logs
        .iter()
        .map(|p| (p, std::fs::read_to_string(p).expect("read run log")))
        .collect();
    let (log, _) = transcripts
        .iter()
        .find(|(_, body)| body.contains("run_cmd: echo fired > out.txt"))
        .unwrap_or_else(|| panic!("no attempt log holds the run's narration: {transcripts:?}"));

    // §3/§5 (as amended): the transcript is `run.log` INSIDE the grammar-named attempt
    // dir, with no `<name>.log` sibling left beside it.
    let scratch = log.parent().expect("`run.log` sits inside an attempt dir");
    assert!(scratch.is_dir(), "the attempt's scratch dir holds its log");
    assert_eq!(log.file_name().expect("name"), "run.log");
    let sibling = scratch.with_extension("log");
    assert!(
        !sibling.exists(),
        "no `<name>.log` sibling remains: {sibling:?}"
    );
}

/// A gitea config whose claimed attempt runs a **nested** `run_workflow`. The service `run`s `run_workflow outer`, `outer` `run_workflow`s
/// `inner`, and `inner` runs the `run_cmd` leaf. A vendor `CallerPrepared` trigger owns its
/// own per-attempt dir-mint seam, and before this fix it armed only `run.log` there — so
/// every card-board pipeline (selfdev, the `*_dev`/`*_grooming` services) persisted **0**
/// `trace.jsonl` despite a live-broadcast tree. `done.marker` guards idempotency across the
/// interval's polls.
fn dir_for_gitea_nested(forge: &Loopback) -> tempfile::TempDir {
    let dir = dir_with_config("placeholder");
    let config = format!(
        r#"
        workflow inner {{
          run_cmd "echo fired > out.txt"
          run_cmd "touch done.marker"
        }}
        workflow outer {{
          run_workflow inner
        }}
        service worker {{
          work_dir "{root}"
          trigger gitea {{
            base_url "{base}"
            repo "acme/widgets"
            token "PAT"
            source_label "afkd/ready"
            poll_interval 100ms
            on_claim {{ assign_me }}
          }}
          run {{ if run_cmd "test ! -f done.marker" {{ run_workflow outer }} }}
        }}
        "#,
        root = dir.path().display(),
        base = forge.base_url(),
    );
    std::fs::write(main_conf(dir.path()), config).expect("write nested gitea config");
    dir
}

/// The `opened` trace events of one `trace.jsonl` as `(id, parent, kind, label)`, the shape
/// the client fold reads. `closed` lines are dropped (the tree structure lives in `opened`).
fn opened_nodes(trace: &str) -> Vec<(u64, Option<u64>, String, String)> {
    trace
        .lines()
        .filter_map(|line| {
            let v: serde_json::Value = serde_json::from_str(line).ok()?;
            if v["ev"] != "opened" {
                return None;
            }
            Some((
                v["id"].as_u64()?,
                v["parent"].as_u64(),
                v["kind"].as_str()?.to_string(),
                v["label"].as_str().unwrap_or_default().to_string(),
            ))
        })
        .collect()
}

/// This is the seam-level equivalent of a develop service (same `CallerPrepared` +
/// nested-`run_workflow` shape), driven through the whole binary against a loopback gitea.
/// Before the fix the attempt armed only `run.log`, so `run_traces` came back empty; the
/// single-level/keyless controls live in `e2e_run`.
#[test]
fn gitea_nested_run_workflow_writes_a_full_trace() {
    let forge = forge_with(ELIGIBLE);
    let dir = dir_for_gitea_nested(&forge);

    let out = run_observing(dir.path(), DONE);
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The vendor CallerPrepared attempt now arms a `trace.jsonl` — the disk leg that was
    // dropped for every nested-workflow pipeline.
    let traces = run_traces(dir.path(), "worker");
    assert!(
        !traces.is_empty(),
        "the claimed attempt left no `trace.jsonl` under `<state dir>/runs/worker/` — the vendor trace seam is unarmed"
    );

    // Existential: a later empty-guard poll may mint its own (nodeless) run dir, and the
    // collision-suffixed names do not sort chronologically — so `find` the attempt that ran
    // the work, then assert the nested tree inside it.
    let (trace_path, nodes) = traces
        .iter()
        .map(|p| {
            (
                p,
                opened_nodes(&std::fs::read_to_string(p).expect("read trace")),
            )
        })
        .find(|(_, nodes)| {
            nodes
                .iter()
                .any(|(_, _, kind, label)| kind == "cmd" && label == "echo fired > out.txt")
        })
        .unwrap_or_else(|| panic!("no attempt trace holds the run's leaf cmd: {traces:?}"));

    // The nested shape: an `outer` Workflow node, an `inner` Workflow node parented onto it
    // (a `run_workflow` inside another `run_workflow`), and the leaf Cmd parented onto
    // `inner` — the full workflow → sub-workflow → tool structure the run tree/peek folds.
    let find = |kind: &str, label: &str| {
        nodes
            .iter()
            .find(|(_, _, k, l)| k == kind && l == label)
            .map(|(id, parent, _, _)| (*id, *parent))
    };
    let outer = find("workflow", "outer")
        .unwrap_or_else(|| panic!("no `outer` workflow node in {trace_path:?}: {nodes:?}"));
    let inner = find("workflow", "inner")
        .unwrap_or_else(|| panic!("no `inner` workflow node in {trace_path:?}: {nodes:?}"));
    let leaf = find("cmd", "echo fired > out.txt")
        .unwrap_or_else(|| panic!("no leaf cmd node in {trace_path:?}: {nodes:?}"));
    assert_eq!(
        inner.1,
        Some(outer.0),
        "the inner `run_workflow` nests under the outer one: {nodes:?}"
    );
    assert_eq!(
        leaf.1,
        Some(inner.0),
        "the leaf cmd runs inside the inner sub-workflow: {nodes:?}"
    );

    // Parity of the two disk legs: the same attempt dir also holds a `run.log` (the tee the
    // trace seam mirrors), so the fix armed both, not one.
    assert!(
        trace_path
            .parent()
            .expect("trace sits in an attempt dir")
            .join("run.log")
            .is_file(),
        "the attempt holds both `run.log` and `trace.jsonl`"
    );
}

/// Move-on-start: the `on_claim { label_add }` claim reflection posts the claimed
/// label to the issue before the steps run — observed as a captured `POST` to the
/// issue's labels endpoint, alongside the produced marker.
#[test]
fn gitea_on_claim_labels_the_issue_before_the_steps_run() {
    let forge = forge_with(ELIGIBLE);
    let dir = dir_for_gitea(
        &forge,
        r#"on_claim { assign_me; label_add "afkd/claimed" }"#,
        GUARDED_BODY,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.saw_body("POST", "/issues/1/labels", "afkd/claimed"),
        "on_claim added the claimed label to the issue"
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
/// (`"assignees":[]`). The single-issue read answers "assigned to bot" — what
/// `on_claim { assign_me }` left behind — so the self-scoped `unassign` has afkd's
/// own row to remove and the resulting set is empty.
#[test]
fn gitea_faulting_run_applies_on_fail_unassign() {
    let forge = forge_gitea(ELIGIBLE, &comment_thread(&[OUR_MARKER]), ISSUE_ASSIGNED);
    let dir = dir_for_gitea(
        &forge,
        r#"on_claim { assign_me } on_fail { unassign }"#,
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

/// Claim lost → no fire, claim released: an eligible issue is claimed (the marker is
/// posted), but the re-read shows an **earlier, still-live rival marker**, so
/// `claim_issue` loses the race, deletes its own marker, and never fires.
///
/// **The window must not be vacuous.** The claim now takes ≥ 1 s (the settle), which
/// is inside `expect_no_fire`'s 800 ms budget — so "the marker never appeared" would
/// pass for the wrong reason. The proof therefore *waits* for the release
/// `DELETE …/issues/comments/<id>` — the positive evidence that the claim ran and
/// lost — and only then asserts no fire. That DELETE is the unique lost-race
/// signature: a **won** claim releases the same marker, but only at run end, having
/// written `DONE` first.
#[test]
fn gitea_lost_claim_releases_and_does_not_fire() {
    let forge = forge_gitea(
        ELIGIBLE,
        &comment_thread(&[RIVAL_MARKER, OUR_MARKER]),
        ISSUE_UNASSIGNED,
    );
    let dir = dir_for_gitea(&forge, r#"on_claim { assign_me }"#, GUARDED_BODY);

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
    // It reached and lost the race: the marker was posted and the log re-read.
    assert!(
        forge.saw_body("POST", "/issues/1/comments", "[afkd-claim] owner=bot"),
        "the claim was attempted before losing"
    );
    assert!(
        forge.saw("GET", "/issues/1/comments"),
        "the claim re-read happened (the race was actually run)"
    );
    // …and nothing of the won path ran: no status label, no `on_claim` assignment.
    assert!(
        !forge.saw_body("POST", "/issues/1/labels", "afkd/claimed"),
        "a lost claim shows no status; captured={:?}",
        forge.captured()
    );
    assert!(!forge.saw("PATCH", "/issues/1"), "and assigns nobody");
}

/// The clarification gate **inside `in_worktree`**: the ask writes its `park`
/// marker into `$AFKD_SCRATCH_DIR` from within the throwaway copy, the gate `fail`s
/// to stop the run, the copy is torn down — and the trigger still finds the marker,
/// so it **parks** the issue instead of failing it.
///
/// The first `run_cmd` stands in for the agent's ask (no worker provider is
/// reachable hermetically); what follows it is the multi-step workflow gate exactly
/// as `docs/configuration.md` teaches it. The park's positive signature is the
/// `DELETE /issues/1/labels/1` releasing the claim: with `on_claim { assign_me }` and
/// no `on_fail` block, nothing else on this path removes a label by id (the claim
/// was won, so `claim_issue` never releases).
///
/// Before the marker moved to scratch this was `Outcome::Failed`: the marker was
/// written into the worktree copy, `git worktree remove --force` deleted it, and the
/// trigger probed the service root and found nothing — the issue stayed claimed
/// forever, since `eligible()` never re-picks a claimed issue.
#[test]
fn gitea_in_worktree_ask_parks_the_issue() {
    if !git_available() {
        eprintln!("SKIP gitea_in_worktree_ask_parks_the_issue: `git` not found on PATH.");
        return;
    }
    // The issue read answers "assigned to bot" — the state `on_claim { assign_me }`
    // leaves behind, and what the park's self-scoped unassign then acts on.
    let forge = forge_gitea(ELIGIBLE, &comment_thread(&[OUR_MARKER]), ISSUE_ASSIGNED);
    let dir = dir_for_gitea(
        &forge,
        r#"on_claim { assign_me }"#,
        r#"in_worktree HEAD {
             run_cmd "touch $AFKD_SCRATCH_DIR/park"
             if run_cmd "test -f $AFKD_SCRATCH_DIR/park" { fail "parked: awaiting a human reply" }
           }"#,
    );
    git_init_repo(dir.path());

    let child = spawn_headless(dir.path(), &[]);
    let parked = forge.wait_saw("DELETE", "/issues/1/labels/1", Duration::from_secs(10));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        parked,
        "the park released the claimed label; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        forge.saw_body("POST", "/issues/1/labels", "afkd/awaiting-reply"),
        "the park labelled the issue awaiting a reply"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/1", r#""assignees":[]"#),
        "the park unassigned the issue"
    );
    assert!(
        !forge.saw_body("PATCH", "/issues/1", "closed"),
        "a parked issue is left open"
    );
}

// --- Trello ----------------------------------------------------------------
//
// The trello factory builds `TrelloClient::with_base(cfg.base_url, key, token)`;
// the loopback base carries no `/1` suffix, so paths route directly off
// `/boards/…`, `/lists/…`, `/cards/…`. Claim is a **comment** posted to the card
// (`POST …/actions/comments`), release a `DELETE …/actions/<id>/comments`. Won vs
// lost is decided entirely by the re-read (`GET …/actions`) plus the id the POST
// hands back — no real clock is read: every post time is recovered from the
// 8-hex-digit ObjectId prefix in the JSON. The one-layer-down parallels driving
// the trigger struct directly live in `crates/trello/tests/`.

/// The two fabricated claim ids. Both post times come from the ObjectId's leading
/// 8 hex digits (`object_id_timestamp`), so they are hermetic — no wall clock. The
/// rival's prefix is one second **earlier** than ours (`0x5f000000` < `0x5f000001`)
/// and well within the 1 h claim lifetime, so a live rival strictly precedes us.
const OURS: &str = "5f0000010000000000000001";
const RIVAL: &str = "5f0000000000000000000002";

/// The served card's `shortLink` — the id in its `trello.com/c/<…>` URL. Every run
/// namespace is named from this, never from the card's `id` (`CARD` here); the two
/// are deliberately distinct so a regression that names from the id cannot pass.
const SHORT_LINK: &str = "9Ywonlbz";

/// The base config for a trello-triggered service rooted at `dir`, pointing the
/// factory's client at the loopback `forge` via the new `base_url` seam. The
/// `board` URL's `/b/BID/` segment is what `derive_board_id` reduces to `BID`.
fn trello_config(dir: &Path, forge: &Loopback, lifecycle: &str, on_trigger: &str) -> String {
    format!(
        r#"
        service worker {{
          work_dir "{root}"
          trigger trello {{
            base_url "{base}"
            board "https://trello.com/b/BID/x"
            api_key "KEY"
            token "TOKEN"
            pick_from "Up for Grabs"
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

/// A controlled `$HOME`/root tempdir seeded with a trello-triggered config built
/// from its own path (so the marker lands in the service root).
fn dir_for_trello(forge: &Loopback, lifecycle: &str, on_trigger: &str) -> tempfile::TempDir {
    let dir = dir_with_config("placeholder");
    std::fs::write(
        main_conf(dir.path()),
        trello_config(dir.path(), forge, lifecycle, on_trigger),
    )
    .expect("write trello config");
    dir
}

/// A trello loopback forge that resolves the `Up for Grabs` source list, lists one
/// card, answers the claim `POST` with our comment id (`OURS`), and answers the
/// claim re-read (`GET …/actions`) with `reread_body` — the sole knob that decides
/// won vs lost. Every claim entry's `data.text` starts with `[afkd-claim]` so the
/// trigger's `is_claim` recognises it. The release `DELETE …/actions/<id>/comments`
/// and the run-end `[afkd-ran]` watermark `POST` ride the routes below (their
/// return values are only logged).
fn trello_forge_reread(reread_body: &str) -> Loopback {
    trello_forge_titled("Fix", reread_body)
}

/// [`trello_forge_reread`] with the served card's `name` under the caller's control —
/// as a **JSON string body**, escapes and all, so a test can serve a title no keyboard
/// types directly. Everything else is identical.
fn trello_forge_titled(name_json: &str, reread_body: &str) -> Loopback {
    Loopback::builder()
        .get(
            "/boards/BID/lists",
            r#"[{"id":"L1","name":"Up for Grabs"}]"#,
        )
        .get(
            "/lists/L1/cards",
            &format!(
                r#"[{{"id":"CARD","name":"{name_json}","desc":"do it","shortLink":"{SHORT_LINK}"}}]"#
            ),
        )
        .post(
            "/cards/CARD/actions/comments",
            &format!(r#"{{"id":"{OURS}","data":{{"text":"[afkd-claim] owner=afkd"}}}}"#),
        )
        .get("/cards/CARD/actions", reread_body)
        // The release delete; the default `[]` would serve it too, but the explicit
        // route documents the lost-race intent.
        .delete(&format!("/cards/CARD/actions/{OURS}/comments"), "{}")
        .start()
}

/// The won re-read: our claim is the sole live comment, so `won_claim` wins it.
fn trello_forge_won() -> Loopback {
    trello_forge_reread(&format!(
        r#"[{{"id":"{OURS}","data":{{"text":"[afkd-claim] owner=afkd"}}}}]"#
    ))
}

/// The lost re-read: an **earlier**, still-live rival claim precedes ours, so
/// `won_claim` returns false and the claim is released.
fn trello_forge_lost() -> Loopback {
    trello_forge_reread(&format!(
        r#"[{{"id":"{RIVAL}","data":{{"text":"[afkd-claim] owner=rival"}}}},{{"id":"{OURS}","data":{{"text":"[afkd-claim] owner=afkd"}}}}]"#
    ))
}

/// Poll → claim: an eligible card is claimed (a comment `POST` on the card) and its
/// `on_trigger` body runs, producing the marker — all through the real binary
/// against the loopback forge. The `base_url` seam is what lets the spawned binary
/// reach the loopback at all.
///
/// The trello claim settle is a fixed ~10 s (`DEFAULT_SETTLE`, not config-driven),
/// which is too tight against `run_observing`'s 10 s sentinel budget, so this test
/// spawns directly (like `expect_no_fire`) and waits with a generous 15 s budget.
/// The won run must not be drained before it fires, so we wait for `DONE` *then* `SIGINT`.
#[test]
fn trello_poll_claims_an_eligible_card_and_runs_it() {
    let forge = trello_forge_won();
    let dir = dir_for_trello(&forge, "", GUARDED_BODY);

    let child = spawn_headless(dir.path(), &[]);
    // Wait past the ~10 s settle for the win to fire, then drain on `SIGINT`.
    let fired = wait_for(&dir.path().join(DONE), Duration::from_secs(15));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(15));

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        fired,
        "the won claim never fired; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(read_trimmed(dir.path(), "out.txt"), "fired");
    assert!(
        forge.saw("GET", "/lists/L1/cards"),
        "the source list was resolved and its cards listed"
    );
    assert!(
        forge.saw("POST", "/cards/CARD/actions/comments"),
        "the claim comment was posted"
    );
}

/// The clarification gate **inside `in_worktree`**, on trello: the ask writes its
/// `park` marker into `$AFKD_SCRATCH_DIR` from within the throwaway copy, the gate
/// `fail`s to stop the run, the copy is torn down — and the trigger still finds the
/// marker, so it **parks** the card instead of failing it.
///
/// The first `run_cmd` stands in for `skills/trello/ask.py` (no worker provider is
/// reachable hermetically); what follows it is the multi-step workflow gate exactly
/// as `docs/configuration.md` teaches it. The park's positive signature is the
/// `POST /cards/CARD/idLabels` attaching `Awaiting Reply` — the state the next
/// beat's board-wide scan re-finds the card by — beside the claim `DELETE`.
///
/// The negative half is the point of the card: `on_fail` is configured with exactly
/// the dead end a parked card used to land in (`Backlog` + a red `Problem` label),
/// and neither reaches the board.
///
/// The two label routes are needed because `add_label` resolves the name against
/// the board before attaching; the default `[]` reply would send it down the
/// create-label branch instead. `GET /boards/BID/cards` falls to the default `[]`,
/// so the parked scan finds nothing and costs one request a beat.
#[test]
fn trello_in_worktree_ask_parks_the_card() {
    if !git_available() {
        eprintln!("SKIP trello_in_worktree_ask_parks_the_card: `git` not found on PATH.");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/boards/BID/lists",
            r#"[{"id":"L1","name":"Up for Grabs"}]"#,
        )
        .get(
            "/lists/L1/cards",
            &format!(r#"[{{"id":"CARD","name":"Fix","desc":"do it","shortLink":"{SHORT_LINK}"}}]"#),
        )
        .post(
            "/cards/CARD/actions/comments",
            &format!(r#"{{"id":"{OURS}","data":{{"text":"[afkd-claim] owner=afkd"}}}}"#),
        )
        .get(
            "/cards/CARD/actions",
            &format!(r#"[{{"id":"{OURS}","data":{{"text":"[afkd-claim] owner=afkd"}}}}]"#),
        )
        .get(
            "/boards/BID/labels",
            r#"[{"id":"LBL","name":"Awaiting Reply"}]"#,
        )
        .post("/cards/CARD/idLabels", "{}")
        .delete(&format!("/cards/CARD/actions/{OURS}/comments"), "{}")
        .start();
    let dir = dir_for_trello(
        &forge,
        r#"on_fail { move_to "Backlog"; add_label "Problem" }"#,
        r#"in_worktree HEAD {
             run_cmd "touch $AFKD_SCRATCH_DIR/park"
             if run_cmd "test -f $AFKD_SCRATCH_DIR/park" { fail "parked: awaiting a human reply" }
           }"#,
    );
    git_init_repo(dir.path());

    let child = spawn_headless(dir.path(), &[]);
    // Past the ~10 s claim settle, then the run and the park.
    let parked = forge.wait_saw("POST", "/cards/CARD/idLabels", Duration::from_secs(25));
    // The park owner marker goes up last, after the badge and the release — so it is
    // the thing to wait for before tearing the daemon down. It shares the claim's
    // comment route, so it is told apart by the body it carries: the **configured**
    // service (`worker`), not the `afkd-<pid>` string the claim comment uses.
    let owned = forge.wait_saw_body(
        "POST",
        "/cards/CARD/actions/comments",
        "[afkd-park] service=worker",
        Duration::from_secs(15),
    );
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(15));

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        parked,
        "the park badged the card; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        forge.saw("DELETE", &format!("/cards/CARD/actions/{OURS}/comments")),
        "the park released the claim comment"
    );
    assert!(
        owned,
        "the park named the service that parked it, over the wire; captured={:?}",
        forge.captured()
    );
    assert!(
        !forge.saw_body(
            "POST",
            "/cards/CARD/actions/comments",
            "[afkd-park] service=afkd-"
        ),
        "the marker carries the configured service, never the pid owner string; captured={:?}",
        forge.captured()
    );
    assert!(
        !forge.saw("PUT", "/cards/CARD"),
        "a parked card does not move: captured={:?}",
        forge.captured()
    );
    assert!(
        !forge.saw("POST", "/boards/BID/labels"),
        "`on_fail`'s `Problem` label was never created, so on_fail never ran"
    );
}

/// A card title as a stranger on a public board can type it, served **JSON-escaped**
/// (the wire form) so the client decodes it into real control characters before the
/// trigger narrates it: an SGR colour pair, an OSC introducer with its `BEL`, an
/// RLO/PDF bidi pair, CJK, and a zero-width space.
const HOSTILE_CARD_TITLE: &str = concat!(
    r#"\u001b[31mRED\u001b[0m \u001b]0;pwned\u0007 "#,
    r#"\u202eEVIL\u202c \u65e5\u672c\u8a9e\u200b"#,
);

/// A forge trigger echoes a work item's title into afkd's narration (`[trello] claimed
/// card "<title>"`), and that title is whatever a stranger typed into a public board. On
/// the **default** console format it used to be written byte-for-byte: the audit measured
/// `ESC=4  U+202E=2` on the daemon's own stdout, i.e. a write primitive on the operator's
/// terminal — enough to clear the screen, repaint over afkd's output, or set the window
/// title.
///
/// This drives the **real producer** (`trello::trigger`'s `claimed_line`) through the
/// **real sink chain** (`RunFileTee` → `BroadcastLogSink` → `StampingSink` → `StdioSink`)
/// in the **real binary**, and reads the process's actual stdout+stderr — the one place the
/// wiring, rather than the transform, is observed. The unit-level halves are
/// `engine::logtext`'s transform tests and `app::parity` criterion 16.
///
/// Shares the ~10 s-settle spawn shape of `trello_poll_claims_an_eligible_card_and_runs_it`.
#[test]
fn trello_narration_of_a_hostile_card_title_reaches_the_console_printable() {
    let forge = trello_forge_titled(
        HOSTILE_CARD_TITLE,
        &format!(r#"[{{"id":"{OURS}","data":{{"text":"[afkd-claim] owner=afkd"}}}}]"#),
    );
    let dir = dir_for_trello(&forge, "", GUARDED_BODY);

    let child = spawn_headless(dir.path(), &[]);
    // Wait past the ~10 s settle for the win to fire, then drain on `SIGINT`.
    let fired = wait_for(&dir.path().join(DONE), Duration::from_secs(15));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(15));

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        fired,
        "the won claim never fired; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The default `--log-format` is the console one, and both streams are the terminal.
    let mut console = out.stdout.clone();
    console.extend_from_slice(&out.stderr);
    let console = String::from_utf8_lossy(&console);

    // Non-vacuity first: the narration really happened, over the hostile title, and the
    // readable run of it survived — this asserts *sanitizing*, not suppression.
    let claimed: Vec<&str> = console
        .lines()
        .filter(|l| l.contains("claimed card"))
        .collect();
    assert!(
        claimed
            .iter()
            .any(|l| l.contains("RED") && l.contains("EVIL") && l.contains("日本語")),
        "the claim narration must carry the title's readable text; console=\n{console}",
    );

    // The audit's measurement, inverted into a gate: not one escape byte and not one
    // invisible format character reaches the operator's terminal.
    assert_eq!(
        console.matches('\u{1b}').count(),
        0,
        "an ESC byte reached the console; console=\n{console:?}",
    );
    for c in ['\u{202e}', '\u{202c}', '\u{200b}'] {
        assert_eq!(
            console.matches(c).count(),
            0,
            "U+{:04X} reached the console; console=\n{console:?}",
            c as u32,
        );
    }
    // The OSC payload survives only as inert printable text (its `BEL` is a C0 and goes).
    assert!(
        claimed.iter().any(|l| l.contains("]0;pwned")),
        "the OSC payload is left as printable residue, not an escape; console=\n{console}",
    );
}

/// **Attribution, observed through the real binary.** A card whose thread carries
/// comments from two distinct board members produces a `task.md` that names each of
/// them, resolved from the actions' `memberCreator` (`fullName`, falling back to
/// `username`) rather than the flat `**human:**` label or the raw `idMemberCreator`.
/// The brief is copied out of the run's scratch dir by the `on_trigger` body —
/// `AFKD_SCRATCH_DIR` is exported to every fire.
///
/// The two members are deliberately asymmetric: one has a `fullName` with non-ASCII
/// text, the other only a `username`, so both legs of the resolution are observed in
/// one brief. Bodies are multi-line/wide — the shapes that break a naive formatter.
///
/// Shares the ~10 s-settle spawn shape of `trello_poll_claims_an_eligible_card_and_runs_it`.
#[test]
fn trello_brief_names_each_commenter_from_the_board_members() {
    // The claim re-read doubles as the comment thread the brief renders: our own
    // claim marker (dropped as bookkeeping) plus two humans, whose order comes from
    // their ObjectId timestamps, not their position here.
    let forge = trello_forge_reread(&format!(
        concat!(
            r#"[{{"id":"{ours}","data":{{"text":"[afkd-claim] owner=afkd"}}}},"#,
            r#"{{"id":"5f0000030000000000000003","idMemberCreator":"5f4d1c2b9a0000000000bb02","#,
            r#""memberCreator":{{"username":"bjones"}},"#,
            r#""data":{{"text":"disagree — the retry path already handles that 🙂"}}}},"#,
            r#"{{"id":"5f0000020000000000000002","idMemberCreator":"5f4d1c2b9a0000000000aa01","#,
            r#""memberCreator":{{"fullName":"Álvaro Pérez","username":"alvaro"}},"#,
            r#""data":{{"text":"this breaks the retry path when the token expires:\n\n    GET /v1 401\n"}}}}]"#,
        ),
        ours = OURS
    ));
    let dir = dir_for_trello(
        &forge,
        "",
        r#"if run_cmd "test ! -f done.marker" { run_cmd "cp \"$AFKD_SCRATCH_DIR/task.md\" brief.txt"; run_cmd "touch done.marker" }"#,
    );

    let child = spawn_headless(dir.path(), &[]);
    let fired = wait_for(&dir.path().join(DONE), Duration::from_secs(15));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(15));

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        fired,
        "the won claim never fired; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let brief = std::fs::read_to_string(dir.path().join("brief.txt")).expect("brief copied out");
    assert_eq!(
        brief,
        afkd_forge::brief::framed(
            "trello",
            "card",
            SHORT_LINK,
            "Fix\n\ndo it\n\n## New comments\n\
             \n**Álvaro Pérez:** this breaks the retry path when the token expires:\
             \n\n    GET /v1 401\n\
             \n**bjones:** disagree — the retry path already handles that 🙂\n"
        ),
        "each commenter is named: fullName where present, username otherwise"
    );
    // Neither shape this replaced survives: no flat role label, no raw member id.
    assert!(!brief.contains("**human:**"), "{brief}");
    assert!(!brief.contains("5f4d1c2b9a"), "no raw member id: {brief}");
    // The name resolution is pinned on the wire, not left to Trello's defaults.
    // (The loopback routes on path alone, so the query is asserted off `target`.)
    assert!(
        forge.captured().iter().any(|c| {
            c.method == "GET"
                && c.path() == "/cards/CARD/actions"
                && c.target
                    .contains("memberCreator_fields=fullName%2Cusername")
        }),
        "the comment read asks for the creator fields the brief attributes with"
    );
}

/// Claim lost → no fire, claim released: the re-read shows an **earlier**, still-live
/// rival claim, so `won_claim` returns false, the claim comment is released
/// (`DELETE …/actions/<id>/comments`), and no fire happens.
///
/// The lost discriminator is weaker than the forge triggers': trello deletes the
/// claim comment on **both** the won (release + `[afkd-ran]` watermark) and lost
/// (release) paths, so a bare "a DELETE happened" does not discriminate. The proof
/// is therefore **(release DELETE seen) ∧ (marker absent)** — distinctive only
/// because a *won* run would have written `DONE`. The no-fire check must be made
/// **after** waiting past the settle for the DELETE: an interrupt during the settle
/// (`try_claim_next`'s `Interrupted` arm) *also* deletes the claim, so we wait for
/// the release DELETE (which only appears after the ~10 s settle and the losing
/// re-read) and only then drain — the observed DELETE is the lost-race release, not
/// an abandon delete. Do not "simplify" this to a short no-fire window: even a won
/// run has not fired by then.
#[test]
fn trello_lost_claim_releases_and_does_not_fire() {
    let forge = trello_forge_lost();
    let dir = dir_for_trello(&forge, "", GUARDED_BODY);

    let child = spawn_headless(dir.path(), &[]);
    // Let the settle complete: the release DELETE only appears after the ~10 s
    // settle and the losing re-read, so it is the lost-race release, not an abandon.
    let released = forge.wait_saw("DELETE", "/cards/CARD/actions/", Duration::from_secs(15));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(15));

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        released,
        "the lost claim released its claim comment (the DELETE by id)"
    );
    // It reached and lost the race: the claim POST and the re-read fired.
    assert!(
        forge.saw("POST", "/cards/CARD/actions/comments"),
        "the claim was attempted (comment posted) before losing"
    );
    assert!(
        forge.saw("GET", "/cards/CARD/actions"),
        "the claim re-read happened (the race was actually run)"
    );
    // The lost-race half of the discriminator: no fire, so the marker is absent.
    assert!(
        !dir.path().join(DONE).exists(),
        "a lost claim never fires, so the marker stays absent"
    );
}

/// **The `min_age` intake gate, observed through the real binary.** A card a human
/// is still typing sits at the head of `pick_from`; the settled card under it is the
/// one that gets claimed and run, in that same poll.
///
/// The fresh card is dated **now** and the settled one at `0x5f000000` (2020), both
/// out of their own 24-hex ObjectId ids — the free route, so the board is never asked
/// for a creation time. Its brief is deliberately the mid-write shape the gate exists
/// for: a truncated multi-line description with a wide/emoji tail, which is exactly
/// the half-finished text a claim would otherwise snapshot into `task.md`.
///
/// The gate runs before the claim post, so the discriminator is that the young card
/// is never written to at all: no comment `POST` and no `GET` of its actions.
/// Shares the ~10 s-settle spawn shape of `trello_poll_claims_an_eligible_card_and_runs_it`.
#[test]
fn trello_min_age_holds_a_fresh_card_and_claims_the_settled_one_under_it() {
    // The head card's id carries this second as its ObjectId prefix, so it stays
    // minutes-young against `min_age 10m` for the whole test, with no sleeping.
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after the epoch")
        .as_secs();
    let fresh = format!("{now_secs:08x}0000000000000009");
    let settled = "5f0000000000000000000008";
    let forge = Loopback::builder()
        .get(
            "/boards/BID/lists",
            r#"[{"id":"L1","name":"Up for Grabs"}]"#,
        )
        .get(
            "/lists/L1/cards",
            &format!(
                concat!(
                    r#"[{{"id":"{fresh}","name":"Rework the retry path 🔁","#,
                    r#""desc":"when the token expires mid-run we\n\n  - retry once\n  - then giv","#,
                    r#""shortLink":"FrEsHcRd"}},"#,
                    r#"{{"id":"{settled}","name":"Fix","desc":"do it","shortLink":"{SHORT_LINK}"}}]"#,
                ),
                fresh = fresh,
                settled = settled,
                SHORT_LINK = SHORT_LINK,
            ),
        )
        .post(
            &format!("/cards/{settled}/actions/comments"),
            &format!(r#"{{"id":"{OURS}","data":{{"text":"[afkd-claim] owner=afkd"}}}}"#),
        )
        .get(
            &format!("/cards/{settled}/actions"),
            &format!(r#"[{{"id":"{OURS}","data":{{"text":"[afkd-claim] owner=afkd"}}}}]"#),
        )
        .delete(&format!("/cards/{settled}/actions/{OURS}/comments"), "{}")
        .start();
    // The trigger block's raw text slot carries the gate under test.
    let dir = dir_for_trello(&forge, "min_age 10m", GUARDED_BODY);

    let child = spawn_headless(dir.path(), &[]);
    // Wait past the ~10 s settle for the win to fire, then drain on `SIGINT`.
    let fired = wait_for(&dir.path().join(DONE), Duration::from_secs(15));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(15));

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        fired,
        "the settled card never fired; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        forge.saw("POST", &format!("/cards/{settled}/actions/comments")),
        "the settled card under the fresh one was claimed in the same poll"
    );
    // The young head card is untouched: the gate is a skip that runs before the
    // claim post, so it receives neither a comment nor any read of its own.
    assert!(
        !forge.saw("POST", &format!("/cards/{fresh}")),
        "a card younger than `min_age` must not be written to; saw {:?}",
        forge.captured(),
    );
    assert!(
        !forge.saw("GET", &format!("/cards/{fresh}")),
        "the card's own id dated it, so the board is never asked; saw {:?}",
        forge.captured(),
    );
}

/// Naming: every namespace a claimed card mints is named from the card's **short
/// link** (the id in its `trello.com/c/<…>` URL), never from the internal
/// `id` (`CARD`) — while `TRELLO_CARD_ID`, the handle the API and the agent skills key
/// on, keeps carrying that canonical id.
///
/// The run name is minted once, at one site, and feeds several namespaces. Observed here
/// through the real binary:
///   - the per-run scratch dir `<state dir>/runs/worker/<stamp>-card-9Ywonlbz-1/`,
///   - its `run.log` (the dir the log sits in *is* the name),
///   - the `RunToken`, read back as the branch `in_worktree` cuts — the run itself
///     reports it, via `git rev-parse` inside the copy, into the real checkout.
///
/// And the other half of the split, which must *not* follow the name:
///   - `$TRELLO_CARD_ID` in the run environment, which stays the canonical card `id`.
///
/// Needs a git repo for `in_worktree` to cut a copy from `HEAD`; skips loudly when
/// `git` is absent, like `e2e_worktree`. Asserts the attempt's `run.log`, which every
/// supervised run now tees on the headless run path (ADR-0050 §4, as amended), so it
/// runs headless like its sibling `trello_poll_claims_an_eligible_card_and_runs_it` —
/// spawned directly with a generous budget against the same fixed ~10 s claim settle
/// (this body also cuts a worktree).
#[test]
fn trello_names_run_dir_and_worktree_branch_from_the_short_link() {
    if !git_available() {
        eprintln!("SKIP e2e_trigger_forge: `git` not found on PATH (the afkd-trello naming unit tests remain the proof).");
        return;
    }
    let forge = trello_forge_won();
    let dir = dir_with_config("placeholder");
    let root = dir.path().display().to_string();
    // The worktree copy is the cwd inside the block, so the branch it reports is
    // redirected back out to the real checkout by absolute path.
    let body = format!(
        r#"if run_cmd "test ! -f done.marker" {{
             run_cmd "echo $TRELLO_CARD_ID > card-id.txt"
             in_worktree HEAD {{ run_cmd "git rev-parse --abbrev-ref HEAD > {root}/branch.txt" }}
             run_cmd "touch done.marker"
           }}"#
    );
    std::fs::write(
        main_conf(dir.path()),
        trello_config(dir.path(), &forge, "", &body),
    )
    .expect("write trello config");
    git_init_repo(dir.path());

    let child = spawn_headless(dir.path(), &[]);
    // Wait past the ~10 s settle for the win to fire, then drain on `SIGINT`.
    let fired = wait_for(&dir.path().join(DONE), Duration::from_secs(20));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(15));

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        fired,
        "the won claim never fired; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The env keeps the canonical card id; the names do not.
    assert_eq!(read_trimmed(dir.path(), "card-id.txt"), "CARD");

    // The worktree branch `afkd/run/<token>`, as the run itself saw it.
    let branch = read_trimmed(dir.path(), "branch.txt");
    let expected_suffix = format!("-card-{SHORT_LINK}-1");
    assert!(
        branch.starts_with("afkd/run/") && branch.ends_with(&expected_suffix),
        "the worktree branch is named from the short link, got {branch:?}"
    );
    assert!(
        !branch.contains("card-CARD"),
        "the worktree branch must not be named from the internal card id: {branch:?}"
    );

    // The scratch dir the token also names, holding the attempt's `run.log`.
    let logs = run_logs(dir.path(), "worker");
    assert!(
        !logs.is_empty(),
        "the claimed attempt left no `run.log` under `<state dir>/runs/worker/`"
    );
    // Existential, never positional: the trigger keeps polling, so a later attempt may
    // have minted a run dir of its own (its guarded body does no work).
    let names: Vec<String> = logs
        .iter()
        .map(|p| {
            p.parent()
                .and_then(|d| d.file_name())
                .expect("`run.log` sits inside an attempt dir")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        names.iter().any(|n| n.ends_with(&expected_suffix)),
        "no attempt dir is named from the short link: {names:?}"
    );
    assert!(
        !names.iter().any(|n| n.contains("card-CARD")),
        "an attempt dir was named from the internal card id: {names:?}"
    );
    // The branch and the scratch dir come from the one `RunToken`, so they agree —
    // qualified by the service name (`worker`), which the wiring prepends to the
    // repo-global worktree namespaces so two services sharing a `work_dir` never
    // collide (`afkd/run/<service>/<token>`).
    assert!(
        names
            .iter()
            .any(|n| branch == format!("afkd/run/worker/{n}")),
        "branch {branch:?} names the same run as one of the attempt dirs {names:?}"
    );
}

// --- GitHub ----------------------------------------------------------------
//
// The github factory builds `Github::new(cfg.host, token)`; a non-`github.com`
// host (our loopback) resolves to the GHES `…/api/v3` base, so every path hangs
// off `/api/v3`. The claim is a `[afkd-claim]` **marker comment** (`POST
// …/issues/1/comments`, decided by the `GET …/comments` re-read, released by the
// repo-scoped `DELETE …/issues/comments/{id}`); the assignee and the labels
// (`afkd/ready` source / `afkd/claimed` status) are what it shows afterwards.

/// The base config for a github-triggered service rooted at `dir`, pointing the
/// factory's client at the loopback `forge` via the `host` key.
fn github_config(dir: &Path, forge: &Loopback, lifecycle: &str, on_trigger: &str) -> String {
    format!(
        r#"
        service worker {{
          work_dir "{root}"
          trigger github {{
            host "{base}"
            repo "acme/widgets"
            token "PAT"
            source_label "afkd/ready"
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

/// A controlled `$HOME`/root tempdir seeded with a github-triggered config built
/// from its own path (so the marker lands in the service root).
fn dir_for_github(forge: &Loopback, lifecycle: &str, on_trigger: &str) -> tempfile::TempDir {
    let dir = dir_with_config("placeholder");
    std::fs::write(
        main_conf(dir.path()),
        github_config(dir.path(), forge, lifecycle, on_trigger),
    )
    .expect("write github config");
    dir
}

/// One eligible open issue (source label, no claimed label, unassigned).
const GH_ELIGIBLE: &str = r#"[{"number":1,"title":"Fix","body":"do it","state":"open","labels":[{"name":"afkd/ready"}],"assignees":[]}]"#;
/// The single-issue read the assignee verbs make; the claim itself never reads it.
const GH_ISSUE: &str =
    r#"{"number":1,"title":"Fix","body":"do it","state":"open","labels":[],"assignees":[]}"#;
/// The claim's re-read holding our marker alone: the claim is **won**.
fn gh_won_thread() -> String {
    comment_thread(&[OUR_MARKER])
}
/// The re-read holding an earlier, still-live **rival** marker beside ours: the
/// claim is **lost** and our marker released.
fn gh_rival_thread() -> String {
    comment_thread(&[RIVAL_MARKER, OUR_MARKER])
}

/// A github loopback forge whose authenticated user is `bot`, listing one open,
/// unclaimed, source-labelled issue #1, and answering the claim's marker `POST`
/// and its re-read (`GET …/issues/1/comments`) with `comments` — the sole knob
/// that decides won vs lost. The stamps in those markers are the fixture: the
/// re-read must carry our marker under the id the `POST` returned, or `won_claim`
/// cannot find us and every claim is lost.
fn github_forge_thread(issue_list: &str, comments: &str) -> Loopback {
    Loopback::builder()
        .get("/api/v3/user", r#"{"login":"bot"}"#)
        .get("/api/v3/repos/acme/widgets/issues", issue_list)
        // Read by `assign_me`/`unassign` only — the claim is a marker now.
        .get("/api/v3/repos/acme/widgets/issues/1", GH_ISSUE)
        // The claim: post the marker (answered with the created comment, whose id
        // the claim recognises itself by), then re-read the log it decides from.
        .post("/api/v3/repos/acme/widgets/issues/1/comments", OUR_MARKER)
        .get("/api/v3/repos/acme/widgets/issues/1/comments", comments)
        // The marker release — a lost race, an abandoned claim, or the run end.
        // Repo-scoped, per GitHub's own path shape.
        .delete(
            &format!("/api/v3/repos/acme/widgets/issues/comments/{CLAIM_ID}"),
            "{}",
        )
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
    github_forge_thread(issue_list, &gh_won_thread())
}

/// Poll → claim: an eligible github issue is claimed (the `[afkd-claim]` marker
/// posted on its comment log, then re-read and decided) and its `on_trigger` body
/// runs, producing the marker file — all through the real binary against the
/// loopback forge. The `/api/v3` prefix on the poll proves the GHES host
/// resolution.
#[test]
fn github_poll_claims_an_eligible_issue_and_runs_it() {
    let forge = github_forge_with(GH_ELIGIBLE);
    let dir = dir_for_github(&forge, r#"on_claim { assign_me }"#, GUARDED_BODY);

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "out.txt"), "fired");
    assert!(
        forge.saw("GET", "/api/v3/repos/acme/widgets/issues"),
        "the forge was polled under the GHES /api/v3 base"
    );
    assert!(
        forge.saw_body("POST", "/issues/1/comments", "[afkd-claim] owner=bot"),
        "the eligible issue was claimed with a marker comment; captured={:?}",
        forge.captured()
    );
    assert!(
        forge.saw("GET", "/issues/1/comments"),
        "the claim re-read the comment log it decides from"
    );
    assert!(
        forge.saw_body("POST", "/issues/1/assignees", "bot"),
        "and the on_claim assign_me showed the status"
    );
}

/// Claim lost → no fire, claim released: an eligible github issue is claimed (the
/// marker is posted), but the re-read shows an **earlier, still-live rival
/// marker**, so `claim_issue` loses the race, deletes its own marker, and never
/// fires.
///
/// **The window must not be vacuous.** The claim now takes ≥ 1 s (the settle),
/// which is inside `expect_no_fire`'s 800 ms budget — so "the marker never
/// appeared" would pass for the wrong reason. The proof therefore *waits* for the
/// release `DELETE …/issues/comments/<id>` — the positive evidence that the claim
/// ran and lost — and only then asserts no fire. That DELETE is the unique
/// lost-race signature here: a **won** claim releases the same marker, but only at
/// run end, having written `DONE` first.
#[test]
fn github_lost_claim_releases_and_does_not_fire() {
    let forge = github_forge_thread(GH_ELIGIBLE, &gh_rival_thread());
    let dir = dir_for_github(&forge, r#"on_claim { assign_me }"#, GUARDED_BODY);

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
    // It reached and lost the race: the marker was posted and the log re-read.
    assert!(
        forge.saw_body("POST", "/issues/1/comments", "[afkd-claim] owner=bot"),
        "the claim was attempted before losing"
    );
    assert!(
        forge.saw("GET", "/issues/1/comments"),
        "the claim re-read happened (the race was actually run)"
    );
    // …and nothing of the won path ran: no status label, no `on_claim` assignment.
    assert!(
        !forge.saw_body("POST", "/issues/1/labels", "afkd/claimed"),
        "a lost claim shows no status; captured={:?}",
        forge.captured()
    );
    assert!(
        !forge.saw("POST", "/issues/1/assignees"),
        "and assigns nobody"
    );
}

/// ADR-0059 — the stale-claim reaper for github, end-to-end through the headless
/// binary. A previous run's crash left issue #7 claimed; on startup the daemon
/// reads its persisted journal — the frozen crash-victim set — and the github
/// trigger releases that claim on the forge: remove `afkd/claimed` by name, take
/// back **only the bot's** assignee row, and **delete the stranded claim marker**,
/// whose id the three-part journal key carries. The poll returns no new eligible
/// issue, so the only forge writes are the reap's.
#[test]
fn github_reaps_a_crashed_runs_stale_claim_on_startup() {
    let forge = Loopback::builder()
        .get("/api/v3/user", r#"{"login":"bot"}"#)
        .get("/api/v3/repos/acme/widgets/issues", "[]")
        .delete(
            "/api/v3/repos/acme/widgets/issues/7/labels/afkd%2Fclaimed",
            "{}",
        )
        .delete("/api/v3/repos/acme/widgets/issues/7/assignees", "{}")
        .delete("/api/v3/repos/acme/widgets/issues/comments/4242", "{}")
        .default_body("{}")
        .start();
    let dir = dir_for_github(&forge, "", GUARDED_BODY);

    // Seed the persisted journal a previous run left: the service `worker` was
    // mid-fire on `acme/widgets#7`, holding claim marker `4242`, when it crashed.
    seed_claim_journal(dir.path(), r#"{"worker":["acme/widgets#7#4242"]}"#);

    let child = spawn_headless(dir.path(), &[]);
    let released = forge.wait_saw(
        "DELETE",
        "/repos/acme/widgets/issues/comments/4242",
        Duration::from_secs(10),
    );
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        released,
        "the crashed run's claim marker must be deleted on startup; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        forge.saw("DELETE", "/repos/acme/widgets/issues/7/labels/"),
        "the reap also drops the claimed status label, by name; captured={:?}",
        forge.captured()
    );
    assert!(
        forge.saw_body("DELETE", "/issues/7/assignees", "bot"),
        "and takes back only afkd's own assignee row; captured={:?}",
        forge.captured()
    );
    // The journal entry is cleared after the release (so it is not reaped again).
    let journal =
        std::fs::read_to_string(state_dir(dir.path()).join("claims.json")).unwrap_or_default();
    assert!(
        !journal.contains("widgets#7"),
        "the reaped claim is cleared from the journal: {journal}"
    );
}

// --- GitLab ----------------------------------------------------------------
//
// The gitlab factory builds `Gitlab::new(cfg.base_url, token)`; paths hang off
// `/api/v4/` with the project **percent-encoded** (`acme/widgets` →
// `acme%2Fwidgets`). The user lookup returns a numeric **id**; the whole status
// lifecycle (assign / add_labels / remove_labels / state_event) lands on a single
// **`PUT …/issues/1`**, discriminated by body. Labels are `afkd::ready` /
// `afkd::claimed`; eligibility state is `"opened"`.
//
// The claim is a `[afkd-claim]` **marker note** (`POST …/issues/1/notes`, decided by
// the `GET …/notes` re-read, released by the **item-scoped**
// `DELETE …/issues/1/notes/{id}` — GitLab scopes a note delete to its item, unlike
// the repo-scoped comment paths at gitea and github); the assignee and the labels
// are what it shows afterwards.

/// The base config for a gitlab-triggered service rooted at `dir`, pointing the
/// factory's client at the loopback `forge` via the `base_url` key.
fn gitlab_config(dir: &Path, forge: &Loopback, lifecycle: &str, on_trigger: &str) -> String {
    format!(
        r#"
        service worker {{
          work_dir "{root}"
          trigger gitlab {{
            base_url "{base}"
            project "acme/widgets"
            token "PAT"
            source_label "afkd::ready"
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

/// A controlled `$HOME`/root tempdir seeded with a gitlab-triggered config built
/// from its own path (so the marker lands in the service root).
fn dir_for_gitlab(forge: &Loopback, lifecycle: &str, on_trigger: &str) -> tempfile::TempDir {
    let dir = dir_with_config("placeholder");
    std::fs::write(
        main_conf(dir.path()),
        gitlab_config(dir.path(), forge, lifecycle, on_trigger),
    )
    .expect("write gitlab config");
    dir
}

/// One eligible opened issue (source label, no claimed label, unassigned).
const GL_ELIGIBLE: &str = r#"[{"iid":1,"title":"Fix","description":"do it","state":"opened","labels":["afkd::ready"],"assignees":[]}]"#;
/// The single-issue read the assignee verbs make; the claim itself never reads it.
const GL_ISSUE: &str =
    r#"{"iid":1,"title":"Fix","description":"do it","state":"opened","labels":[],"assignees":[]}"#;

/// The id the claim's `POST …/notes` hands back — so the id the re-read must carry
/// our marker under, and the one the release `DELETE`s.
const GL_CLAIM_ID: u64 = 6744;
/// Our own claim marker, as the `POST` answers it and as the re-read carries it.
/// GitLab needs its **own** marker constants: a note's author is
/// `"author":{"id":…,"username":…}`, not the forges' `"user":{"login":…}`.
/// **The stamps are the fixture:** an omitted `created_at` decodes as the epoch, so
/// the marker would read as aged out; and the re-read must hold our marker under the
/// id the `POST` returned or `won_claim` cannot find us and every claim is lost.
const GL_OUR_MARKER: &str = r#"{"id":6744,"body":"[afkd-claim] owner=bot","author":{"id":7,"username":"bot"},
     "created_at":"2026-07-20T09:06:00Z","updated_at":"2026-07-20T09:06:00Z"}"#;
/// A rival's marker, posted a minute before ours — live (well inside the 1 h claim
/// lifetime) and strictly earlier in the `(created_at, id)` order, so we lose.
const GL_RIVAL_MARKER: &str = r#"{"id":6700,"body":"[afkd-claim] owner=other-bot","author":{"id":99,"username":"other-bot"},
     "created_at":"2026-07-20T09:05:00Z","updated_at":"2026-07-20T09:05:00Z"}"#;

/// The claim's re-read holding our marker alone: the claim is **won**.
fn gl_won_thread() -> String {
    comment_thread(&[GL_OUR_MARKER])
}
/// The re-read holding an earlier, still-live **rival** marker beside ours: the
/// claim is **lost** and our marker released.
fn gl_rival_thread() -> String {
    comment_thread(&[GL_RIVAL_MARKER, GL_OUR_MARKER])
}

/// A gitlab loopback forge whose authenticated user has id `7`, listing one opened,
/// unclaimed, source-labelled issue #1, and answering the claim's marker `POST` and
/// its re-read (`GET …/issues/1/notes`) with `notes` — the sole knob that decides won
/// vs lost. The whole single-`PUT` status lifecycle (assign / add_labels /
/// remove_labels / state_event) lands on `PUT …/issues/1`.
fn gitlab_forge_thread(issue_list: &str, notes: &str) -> Loopback {
    Loopback::builder()
        .get("/api/v4/user", r#"{"id":7,"username":"bot"}"#)
        .get("/api/v4/projects/acme%2Fwidgets/issues", issue_list)
        // Read by `assign_me`/`unassign` only — the claim is a marker now.
        .get("/api/v4/projects/acme%2Fwidgets/issues/1", GL_ISSUE)
        // The claim: post the marker (answered with the created note, whose id the
        // claim recognises itself by), then re-read the log it decides from.
        .post(
            "/api/v4/projects/acme%2Fwidgets/issues/1/notes",
            GL_OUR_MARKER,
        )
        .get("/api/v4/projects/acme%2Fwidgets/issues/1/notes", notes)
        // The marker release — a lost race, an abandoned claim, or the run end.
        // **Item-scoped**, per GitLab's own path shape.
        .delete(
            &format!("/api/v4/projects/acme%2Fwidgets/issues/1/notes/{GL_CLAIM_ID}"),
            "{}",
        )
        .put("/api/v4/projects/acme%2Fwidgets/issues/1", "{}")
        .start()
}

/// A gitlab loopback forge whose claim re-read shows us the winner (happy path).
fn gitlab_forge_with(issue_list: &str) -> Loopback {
    gitlab_forge_thread(issue_list, &gl_won_thread())
}

/// Poll → claim: an eligible gitlab issue is claimed (the `[afkd-claim]` marker
/// posted on its note log, then re-read and decided) and its `on_trigger` body runs,
/// producing the marker file — all through the real binary against the loopback
/// forge. The poll hits the percent-encoded project path.
#[test]
fn gitlab_poll_claims_an_eligible_issue_and_runs_it() {
    let forge = gitlab_forge_with(GL_ELIGIBLE);
    let dir = dir_for_gitlab(&forge, r#"on_claim { assign_me }"#, GUARDED_BODY);

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "out.txt"), "fired");
    assert!(
        forge.saw("GET", "/api/v4/projects/acme%2Fwidgets/issues"),
        "the forge was polled on the encoded project path"
    );
    assert!(
        forge.saw_body("POST", "/issues/1/notes", "[afkd-claim] owner=bot"),
        "the eligible issue was claimed with a marker note; captured={:?}",
        forge.captured()
    );
    assert!(
        forge.saw("GET", "/issues/1/notes"),
        "the claim re-read the note log it decides from"
    );
    assert!(
        forge.saw_body("PUT", "/issues/1", r#""assignee_ids":[7]"#),
        "and the on_claim assign_me showed the status (id-based, unioned in)"
    );
}

/// Claim lost → no fire, claim released: an eligible gitlab issue is claimed (the
/// marker is posted), but the re-read shows an **earlier, still-live rival marker**,
/// so `claim_item` loses the race, deletes its own marker, and never fires.
///
/// **The window must not be vacuous.** The claim now takes ≥ 1 s (the settle), which
/// is longer than `expect_no_fire`'s 800 ms budget — so "the marker never appeared"
/// would pass for the wrong reason. The proof therefore *waits* for the release
/// `DELETE …/issues/1/notes/<id>` — the positive evidence that the claim ran and lost
/// — and only then asserts no fire. That DELETE is the unique lost-race signature
/// here: a **won** claim releases the same marker, but only at run end, having
/// written `DONE` first.
#[test]
fn gitlab_lost_claim_releases_and_does_not_fire() {
    let forge = gitlab_forge_thread(GL_ELIGIBLE, &gl_rival_thread());
    let dir = dir_for_gitlab(&forge, r#"on_claim { assign_me }"#, GUARDED_BODY);

    let child = spawn_headless(dir.path(), &[]);
    // Past the settle: the release only happens after the losing re-read.
    let released = forge.wait_saw(
        "DELETE",
        &format!("/issues/1/notes/{GL_CLAIM_ID}"),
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
    // It reached and lost the race: the marker was posted and the log re-read.
    assert!(
        forge.saw_body("POST", "/issues/1/notes", "[afkd-claim] owner=bot"),
        "the claim was attempted before losing"
    );
    assert!(
        forge.saw("GET", "/issues/1/notes"),
        "the claim re-read happened (the race was actually run)"
    );
    // …and nothing of the won path ran: no status label, no `on_claim` assignment.
    assert!(
        !forge.saw_body("PUT", "/issues/1", r#""add_labels":"afkd::claimed""#),
        "a lost claim shows no status; captured={:?}",
        forge.captured()
    );
    assert!(
        !forge.saw_body("PUT", "/issues/1", r#""assignee_ids""#),
        "and assigns nobody"
    );
}

/// ADR-0059 — the stale-claim reaper for gitlab, end-to-end through the headless
/// binary. A previous run's crash left issue #7 claimed; on startup the daemon reads
/// its persisted journal — the frozen crash-victim set — and the gitlab trigger
/// releases that claim on the forge: remove `afkd::claimed` by name, take back
/// **only the bot's** assignee row, and **delete the stranded claim marker**, whose
/// id the three-part journal key carries. The poll returns no new eligible issue, so
/// the only forge writes are the reap's.
#[test]
fn gitlab_reaps_a_crashed_runs_stale_claim_on_startup() {
    // Issue #7 as the reaper's `unassign` reads it: the bot plus a human, so the
    // write it makes is the human alone.
    let claimed_issue = r#"{"iid":7,"title":"Fix","description":"","state":"opened","labels":["afkd::claimed"],"assignees":[{"id":42,"username":"robertreviewer"},{"id":7,"username":"bot"}]}"#;
    let forge = Loopback::builder()
        .get("/api/v4/user", r#"{"id":7,"username":"bot"}"#)
        .get("/api/v4/projects/acme%2Fwidgets/issues", "[]")
        .get("/api/v4/projects/acme%2Fwidgets/issues/7", claimed_issue)
        .put("/api/v4/projects/acme%2Fwidgets/issues/7", "{}")
        .delete("/api/v4/projects/acme%2Fwidgets/issues/7/notes/4242", "{}")
        .default_body("{}")
        .start();
    let dir = dir_for_gitlab(&forge, "", GUARDED_BODY);

    // Seed the persisted journal a previous run left: the service `worker` was
    // mid-fire on `acme/widgets#7`, holding claim marker `4242`, when it crashed.
    seed_claim_journal(dir.path(), r#"{"worker":["acme/widgets#7#4242"]}"#);

    let child = spawn_headless(dir.path(), &[]);
    let released = forge.wait_saw("DELETE", "/issues/7/notes/4242", Duration::from_secs(10));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        released,
        "the crashed run's claim marker must be deleted on startup; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        forge.saw_body("PUT", "/issues/7", r#""remove_labels":"afkd::claimed""#),
        "the reap also drops the claimed status label, by name; captured={:?}",
        forge.captured()
    );
    assert!(
        forge.saw_body("PUT", "/issues/7", r#""assignee_ids":[42]"#),
        "and takes back only afkd's own assignee row; captured={:?}",
        forge.captured()
    );
    // The journal entry is cleared after the release (so it is not reaped again).
    let journal =
        std::fs::read_to_string(state_dir(dir.path()).join("claims.json")).unwrap_or_default();
    assert!(
        !journal.contains("widgets#7"),
        "the reaped claim is cleared from the journal: {journal}"
    );
}
