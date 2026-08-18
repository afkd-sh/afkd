//! End-to-end **trigger → agent → skill** pipeline tests: the one seam the rest of
//! the suite proves only in halves. `e2e_trigger_forge.rs` drives a real forge
//! trigger through the binary with a `run_cmd` body; `e2e_skills.rs` drives a
//! bundled skill *standalone*; the engine's fake-`Worker` unit tests
//! (`interp-seam`) exercise `run_agent` in-process. Nothing spawned the real binary
//! and watched a trigger **fire an agent that runs to completion and, through that
//! agent, reaches a skill** — because every runtime-registered worker provider spawns
//! a real vendor binary (here `claude`) the hermetic suite must never invoke.
//!
//! ## The stub-worker mechanism (a PATH stub, no source change)
//!
//! The default worker program is the literal `"claude"`, resolved by `PATH` through
//! the shared spawn chokepoint (`crates/claude/src/worker.rs`); there is no DSL/config
//! knob to change it, and a `#[cfg(test)]` worker kind is not compiled into the spawned
//! binary. So the only hermetic way to redirect `run_agent` through the real binary is
//! to place a fake `claude` first on the child's `PATH`. The stub answers `--version`
//! (the readiness-probe contract), runs the bundled `gitea/post_comment.py` skill
//! against the loopback with the forge env the gitea trigger injected, then prints the
//! terminal `stream-json` success envelope so `classify` → `Finished` → the sequence
//! proceeds. This reuses the real `ClaudeWorker` unchanged and touches no source crate.
//!
//! ## Hermetic + gated
//!
//! Every forge/bot interaction goes through `common::loopback` (client pointed at
//! `127.0.0.1:PORT` via the trigger's `base_url`); the agent side is the PATH stub —
//! no real `claude`, model, or network. Each test **gates on `python3`** (skips loudly
//! via [`python3_available`], the `e2e_skills` idiom) so a python-less CI image stays
//! green. As in the other e2e suites, the config uses the **sentinel-guard** idiom so
//! only the first fire does work, invariant to how many times the interval polls.

mod common;

use std::path::Path;
use std::time::Duration;

use common::loopback::Loopback;
use common::*;

/// The terminal `claude` result envelope the stub prints on stdout — the same
/// literal `classify` maps to `Finished`, so `run_agent` proceeds to the next step.
const SUCCESS_ENVELOPE: &str =
    r#"{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":1}"#;

/// The comment the stubbed agent's skill posts to the forge — the observable side
/// effect Test 1 asserts (a non-placeholder text `post_comment.py` accepts).
const COMMENT: &str = "pipeline reply from the stub agent";

/// One eligible open issue (source label, no claimed label, unassigned).
const ELIGIBLE: &str = r#"[{"number":1,"title":"Fix","body":"do it","state":"open","labels":[{"id":9,"name":"afkd/ready"}],"assignees":[]}]"#;
/// The issue as the claim's *status* writes see it: `assign_me` reads it before
/// writing, and nobody is assigned yet, so the union really does `PATCH`.
const ISSUE_UNASSIGNED: &str =
    r#"{"number":1,"title":"Fix","body":"do it","state":"open","assignees":[],"labels":[]}"#;
/// The same issue once afkd is assigned — the `PATCH` reply.
const WON_REREAD: &str = r#"{"number":1,"title":"Fix","body":"do it","state":"open","assignees":[{"login":"bot"}],"labels":[]}"#;

/// A gitea loopback forge whose authenticated user is `bot`, listing one eligible
/// issue #1, answering the won claim re-read, and — the new route this file needs —
/// accepting the **comment POST** the agent's skill makes. Mirrors
/// `e2e_trigger_forge.rs`'s happy-path forge, plus `/issues/1/comments`.
/// The claim marker the loopback answers the claim's `POST …/comments` with — and,
/// under **the same id**, what its `GET …/comments` re-read returns, so the claim
/// finds itself in the log it decides from and wins. The stamps are spelled out: an
/// omitted `created_at` decodes as the epoch, i.e. a claim aged out long ago.
const CLAIM_MARKER: &str = r#"{"id":6744,"body":"[afkd-claim] owner=bot","user":{"login":"bot"},
     "created_at":"2026-07-20T09:06:00Z","updated_at":"2026-07-20T09:06:00Z"}"#;

fn forge() -> Loopback {
    Loopback::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .get("/api/v1/repos/acme/widgets/issues", ELIGIBLE)
        .get("/api/v1/repos/acme/widgets/issues/1", ISSUE_UNASSIGNED)
        .get(
            "/api/v1/repos/acme/widgets/labels",
            // Both afkd-managed labels, defined and plain: the claim path ensures
            // the repository defines them (creating what is missing, refusing an
            // `exclusive` one) before it claims.
            r#"[{"id":1,"name":"afkd/claimed","exclusive":false},
                {"id":2,"name":"afkd/awaiting-reply","exclusive":false}]"#,
        )
        // The claim's assignee PATCH, and (with `on_done { close }`) the close PATCH —
        // both land on the issue index, discriminated by body.
        .patch("/api/v1/repos/acme/widgets/issues/1", WON_REREAD)
        .post(
            "/api/v1/repos/acme/widgets/issues/1/labels",
            // A label POST answers the issue's RESULTING label list, which is
            // the only proof the label landed — Gitea drops a name the repo does
            // not define and still answers success. Both managed names are here,
            // so the claim's gate and the park's marker each verify.
            r#"[{"id":9,"name":"afkd/ready"},{"id":1,"name":"afkd/claimed"},
                {"id":2,"name":"afkd/awaiting-reply"}]"#,
        )
        // The claim: post the marker, re-read the log it decides from, and release
        // it at run end. The POST route also answers the agent skill's own comment.
        .post("/api/v1/repos/acme/widgets/issues/1/comments", CLAIM_MARKER)
        .get(
            "/api/v1/repos/acme/widgets/issues/1/comments",
            &format!("[{CLAIM_MARKER}]"),
        )
        .delete("/api/v1/repos/acme/widgets/issues/comments/6744", "{}")
        .start()
}

/// The base config for a gitea-triggered service rooted at `dir` whose `on_trigger`
/// body runs a top-level `agent poster` (a `worker claude` the PATH stub stands in
/// for), polling the loopback `forge` every 100 ms for `afkd/ready` issues, with the
/// given `lifecycle` and `body`.
fn pipeline_config(dir: &Path, forge: &Loopback, lifecycle: &str, body: &str) -> String {
    format!(
        r#"
        agent poster {{ worker claude {{ }} }}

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
          run {{ {body} }}
        }}
        "#,
        root = dir.display(),
        base = forge.base_url(),
    )
}

/// A controlled `$HOME`/root tempdir seeded with a pipeline config built from its own
/// path (so markers/artifacts land in the service root).
fn dir_for_pipeline(forge: &Loopback, lifecycle: &str, body: &str) -> tempfile::TempDir {
    let dir = dir_with_config("placeholder");
    std::fs::write(
        dir.path().join(".afkd").join("afkd.conf"),
        pipeline_config(dir.path(), forge, lifecycle, body),
    )
    .expect("write pipeline config");
    dir
}

/// Write an executable `claude` shell stub into a fresh tempdir and return the dir
/// (kept alive by the caller). The stub answers `--version` cheaply (the readiness
/// probe's contract — only `doctor` exercises it, but it keeps the stub honest), then
/// runs the bundled `gitea/post_comment.py` against the loopback using the forge env
/// the gitea trigger injected into its (inherited) environment, and finally prints the
/// terminal `stream-json` success envelope so `classify` → `Finished`. The interpreter
/// and skill are absolute paths interpolated by Rust; `<COMMENT>` is the fixed text.
/// It is not skills-aware (no `--plugin-dir`) — the agent declares no skill, so the
/// stub owns the skill invocation directly, which is enough to reach the forge.
fn stub_claude_dir(comment: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().expect("tempdir for a stub claude");
    let claude = dir.path().join("claude");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
         \"{py}\" \"{skill}\" \"{comment}\" || exit 1\n\
         printf '%s\\n' '{envelope}'\n",
        py = python3_path().display(),
        skill = skill_path("gitea/post_comment.py").display(),
        envelope = SUCCESS_ENVELOPE,
    );
    std::fs::write(&claude, script).expect("write stub claude");
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).expect("mark +x");
    dir
}

/// The run/observe/drain cycle with the stub `claude` leading the child's `PATH`:
/// spawn a bare `afkd`, wait for `sentinel`, drain on `SIGINT`, and assert the sentinel
/// appeared. `PATH` leads with `stub_dir` so `claude` resolves to the stub, and keeps
/// the inherited tail so the guarded body's `sh`/`test`/`touch`/`echo` still resolve —
/// the only new spawn axis this file needs over `common::run_observing`. No `common`
/// signature change: `spawn_headless_with_env` already overlays `extra_env` on the
/// inherited env, and `PATH` is just one entry.
fn run_pipeline(dir: &Path, stub_dir: &Path, sentinel: &str) -> std::process::Output {
    let host_path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{host_path}", stub_dir.display());
    let child = spawn_headless_with_env(dir, &[], &[("PATH", &path)]);
    let appeared = wait_for(&dir.join(sentinel), Duration::from_secs(10));
    // `SIGINT` begins the graceful drain (ADR-0026); the supervisor drains → exit 0.
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        appeared,
        "sentinel `{sentinel}` never appeared; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The sentinel-guarded body that runs the agent then touches the completion marker.
/// The marker is touched **after** `run_agent` returns, so once it exists the agent
/// (and thus the skill's comment POST) has completed. Only the first fire does work.
const RUN_AGENT_BODY: &str =
    r#"if run_cmd "test ! -f done.marker" { run_agent poster; run_cmd "touch done.marker" }"#;

/// Pick → `run_agent` → skill → forge write, end to end. The loopback lists an
/// eligible issue, afkd claims it (assignee `PATCH bot`), the `on_trigger` body runs
/// `run_agent poster`, and the stubbed agent reaches `post_comment.py`, which POSTs the
/// comment. Asserts the pick happened (the claim `PATCH`) and the comment landed (the
/// POST body) — proving the whole chain through the real binary.
#[test]
fn trigger_pick_runs_agent_that_posts_a_skill_comment() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = forge();
    let stub = stub_claude_dir(COMMENT);
    let dir = dir_for_pipeline(&forge, r#"on_claim { assign_me }"#, RUN_AGENT_BODY);

    let out = run_pipeline(dir.path(), stub.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.saw_body("PATCH", "/issues/1", "bot"),
        "the eligible issue was picked (claimed by assigning the bot)"
    );
    assert!(
        forge.saw_body("POST", "/issues/1/comments", COMMENT),
        "the agent reached the skill, which POSTed the comment to the forge"
    );
}

/// The round is marked **done** *because* the agent+skill leg succeeded. With
/// `on_done { close }`, a clean fire closes the issue (a `PATCH` setting state
/// `closed`). `on_done` fires only on a clean fire, and the fire is clean only because
/// `run_agent` returned `Finished` — a non-`Finished` outcome would fault the fire and
/// drive `on_fail`, not `on_done`. So the close ⇔ the agent's reply landed.
#[test]
fn agent_skill_reply_marks_the_round_done() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = forge();
    let stub = stub_claude_dir(COMMENT);
    let dir = dir_for_pipeline(
        &forge,
        r#"on_claim { assign_me } on_done { close }"#,
        RUN_AGENT_BODY,
    );

    let out = run_pipeline(dir.path(), stub.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        forge.saw_body("POST", "/issues/1/comments", COMMENT),
        "the agent's skill reply landed"
    );
    assert!(
        forge.wait_saw("PATCH", "/issues/1", Duration::from_secs(2)),
        "the issue was patched"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/1", "closed"),
        "the clean fire closed the round on_done — because run_agent finished"
    );
}

/// `Finished → Proceed` flows through the whole binary: the step **after**
/// `run_agent` runs. The body writes `after.txt` between `run_agent` and the marker;
/// its content only appears if `run_agent` proceeded (a fault would abort the body
/// before it). The runtime counterpart to the engine's `run_agent_finished_proceeds`.
#[test]
fn run_agent_runs_to_completion_and_the_sequence_proceeds() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = forge();
    let stub = stub_claude_dir(COMMENT);
    let body = r#"if run_cmd "test ! -f done.marker" { run_agent poster; run_cmd "echo proceeded > after.txt"; run_cmd "touch done.marker" }"#;
    let dir = dir_for_pipeline(&forge, r#"on_claim { assign_me }"#, body);

    let out = run_pipeline(dir.path(), stub.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "after.txt"),
        "proceeded",
        "the step after run_agent ran (Finished → Proceed through the binary)"
    );
    assert!(
        forge.saw_body("POST", "/issues/1/comments", COMMENT),
        "the run genuinely reached the skill before proceeding"
    );
}
