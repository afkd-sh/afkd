//! End-to-end tests for the **codex** worker provider, through the real binary.
//!
//! That stub is the contract: it answers `--version` (the readiness probe), asserts
//! the fire staged the agent's skill into **this fire's** `$CODEX_HOME`, runs the
//! bundled `gitea/post_comment.py` from that staged path, and replays the vendor's
//! documented `--json` event stream verbatim, so `classify` → `Finished` and the
//! sequence proceeds.
//!
//! Four legs:
//!
//! 1. a codex agent's documented settings load and `afkd validate` accepts them;
//! 2. an unknown key is rejected with its source line and a did-you-mean hint;
//! 3. `afkd doctor` reports the `codex` CLI as a host need — failing when it is
//!    absent, passing when the stub is on `PATH`;
//! 4. a gitea trigger fires a `worker codex` agent that reaches a staged skill, whose
//!    comment lands on the loopback forge — and the fire's `run.log` / `trace.jsonl`
//!    carry the decoded agent message, the token-only `[OK]` line, and a tool node.
//!
//! Hermetic + gated like the other e2e suites: every forge interaction goes through
//! `common::loopback`, the skill leg gates on `python3`, and the config uses the
//! sentinel-guard idiom so only the first fire does work.

mod common;

use std::path::Path;
use std::time::Duration;

use common::loopback::Loopback;
use common::*;

/// The four documented `codex exec --json` event lines, copied character-for-character
/// from the vendor's sample — the same literals the provider crate's tests decode and
/// classify. The stub replays exactly these.
const THREAD_STARTED: &str =
    r#"{"type":"thread.started","thread_id":"0199a213-81c0-7800-8aa1-bbab2a035a53"}"#;
const ITEM_STARTED: &str = r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","status":"in_progress"}}"#;
const TURN_COMPLETED: &str = r#"{"type":"turn.completed","usage":{"input_tokens":24763,"cached_input_tokens":24448,"output_tokens":122,"reasoning_output_tokens":0}}"#;

/// The sample's `item.completed`, with its `"…"` body replaced by a realistic reply:
/// multi-line and wide/unicode, so the log assertion proves the decoded prose reaches
/// `run.log` framed per physical line rather than as one raw frame.
const ITEM_COMPLETED: &str = r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"デプロイ done\n  - commented on the issue\n  - nothing else touched"}}"#;

/// The comment the stubbed agent's staged skill posts to the forge — the observable
/// side effect the pipeline test asserts.
const COMMENT: &str = "codex pipeline reply from the stub agent";

/// One eligible open issue (source label, no claimed label, unassigned).
const ELIGIBLE: &str = r#"[{"number":1,"title":"Fix","body":"do it","state":"open","labels":[{"id":9,"name":"afkd/ready"}],"assignees":[]}]"#;
/// The claim re-read that shows the issue assigned to **us** (`bot`) with no rival.
const WON_REREAD: &str = r#"{"number":1,"title":"Fix","body":"do it","state":"open","assignees":[{"login":"bot"}],"labels":[]}"#;

/// The card's proposed agent shape, with every documented codex setting.
const CODEXER: &str = r#"
agent codexer {
  timeout 20m
  worker codex {
    model   gpt-5.1-codex
    effort  high
    session "codex-e2e"
  }
}
"#;

/// A complete config wrapping `agent` in an interval-triggered service that invokes it
/// — enough for `validate`/`doctor`, which never fire.
fn config_with(agent: &str) -> String {
    format!(
        "{agent}\nservice tick {{\n  trigger interval {{ every 1h }}\n  \
         run {{ run_agent codexer {{ prompt \"go\" }} }}\n}}\n"
    )
}

#[test]
fn a_codex_config_validates() {
    // The card's proposed shape loads and validates clean: `worker codex` routes to a
    // registered provider (it used to fault as an unknown kind), and each documented
    // setting is recognized.
    let dir = dir_with_config(&config_with(CODEXER));
    let out = run_subcommand(dir.path(), "validate");
    assert_eq!(
        out.status.code(),
        Some(0),
        "a codex agent must validate:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn an_unknown_codex_key_fails_validate_with_a_line_and_a_hint() {
    // A misspelling is rejected at load with the source line and a did-you-mean hint —
    // the provider's own `reject_unknown`, reached through the real binary.
    let agent = "\nagent codexer {\n  worker codex {\n    modle gpt-5.1-codex\n  }\n}\n";
    let dir = dir_with_config(&config_with(agent));
    let out = run_subcommand(dir.path(), "validate");
    assert_ne!(out.status.code(), Some(0), "an unknown key must fault");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("modle"), "the bad key is named: {text}");
    assert!(
        text.contains("did you mean `model`"),
        "the hint points at the real key: {text}"
    );
    assert!(text.contains(":4"), "the source line is reported: {text}");
}

#[test]
fn a_claude_only_key_is_not_a_codex_setting() {
    // Codex has no per-tool rule grammar, so a key that is perfectly legal on a claude
    // agent is an unknown setting here — the card's "naming one is already an
    // unknown-setting error", proven against the binary rather than the unit table.
    let agent =
        "\nagent codexer {\n  worker codex {\n    disallowed_tools \"Bash(git push *)\"\n  }\n}\n";
    let dir = dir_with_config(&config_with(agent));
    let out = run_subcommand(dir.path(), "validate");
    assert_ne!(out.status.code(), Some(0), "a claude-only key must fault");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("disallowed_tools"),
        "the rejected key is named: {text}"
    );
}

/// Write an executable `codex` stub into a fresh tempdir and return the dir (kept
/// alive by the caller). `body` is appended after the `--version` answer, which every
/// stub owes the readiness probe.
fn stub_codex_dir(body: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().expect("tempdir for a stub codex");
    let codex = dir.path().join("codex");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-codex 0.0.0\"; exit 0; fi\n\
         {body}\n",
    );
    std::fs::write(&codex, script).expect("write stub codex");
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).expect("mark +x");
    dir
}

/// A `PATH` holding only `dir` plus the shell essentials, so a probe for `codex`
/// resolves exactly when the stub is there. `/usr/bin:/bin` keeps `sh`/`test` alive
/// for the guarded bodies without dragging in a host-installed vendor CLI.
fn controlled_path(dir: &Path) -> String {
    format!("{}:/usr/bin:/bin", dir.display())
}

#[test]
fn doctor_fails_when_codex_is_absent_and_passes_with_a_stub() {
    // The provider's host-readiness declaration, observed through the real `doctor`:
    // the same config twice, under two different `PATH`s. With a controlled `PATH`
    // holding no `codex`, doctor reports the CLI as a need and exits non-zero; add the
    // stub — which answers `--version` — and the same check passes.
    let dir = dir_with_config(&config_with(CODEXER));
    let empty = tempfile::TempDir::new().expect("an empty PATH dir");

    let absent = run_subcommand_with_env(
        dir.path(),
        "doctor",
        &[("PATH", &controlled_path(empty.path()))],
    );
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&absent.stdout),
        String::from_utf8_lossy(&absent.stderr)
    );
    assert!(
        text.contains("codex"),
        "doctor names the codex CLI as a host need: {text}"
    );
    assert_ne!(
        absent.status.code(),
        Some(0),
        "a missing codex CLI fails the gate: {text}"
    );

    let stub = stub_codex_dir("exit 0");
    let present = run_subcommand_with_env(
        dir.path(),
        "doctor",
        &[("PATH", &controlled_path(stub.path()))],
    );
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&present.stdout),
        String::from_utf8_lossy(&present.stderr)
    );
    assert_eq!(
        present.status.code(),
        Some(0),
        "a resolvable, runnable codex CLI passes the gate: {text}"
    );
}

/// A gitea loopback forge whose authenticated user is `bot`, listing one eligible
/// issue #1, answering the won claim re-read, and accepting the **comment POST** the
/// agent's staged skill makes. Mirrors `e2e_pipeline.rs`'s forge.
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
        .get("/api/v1/repos/acme/widgets/issues/1", WON_REREAD)
        .get(
            "/api/v1/repos/acme/widgets/labels",
            // Both afkd-managed labels, defined and plain: the claim path ensures
            // the repository defines them (creating what is missing, refusing an
            // `exclusive` one) before it claims.
            r#"[{"id":1,"name":"afkd/claimed","exclusive":false},
                {"id":2,"name":"afkd/awaiting-reply","exclusive":false}]"#,
        )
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

/// The sentinel-guarded body that runs the agent then touches the completion marker,
/// so only the first fire does work and the marker means "the agent returned".
const RUN_AGENT_BODY: &str =
    r#"if run_cmd "test ! -f done.marker" { run_agent codexer; run_cmd "touch done.marker" }"#;

/// A controlled `$HOME`/root tempdir seeded with a gitea-triggered service whose body
/// runs a **codex** agent naming the bundled `gitea` skill.
fn dir_for_pipeline(forge: &Loopback) -> tempfile::TempDir {
    let dir = dir_with_config("placeholder");
    let config = format!(
        r#"
        agent codexer {{
          timeout 5m
          worker codex {{ model gpt-5.1-codex; effort high; skills gitea }}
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
          run {{ {RUN_AGENT_BODY} }}
        }}
        "#,
        root = dir.path().display(),
        base = forge.base_url(),
    );
    std::fs::write(dir.path().join(".afkd").join("afkd.conf"), config).expect("write config");
    dir
}

#[test]
fn a_codex_agent_reaches_a_staged_skill_and_narrates_its_run() {
    // The whole chain through the real binary: the gitea trigger claims an issue, the
    // body fires a `worker codex` agent, the provider stages the agent's `gitea` skill
    // into THIS fire's codex home and names it on the spawn, and the stub — which
    // refuses to run unless `$CODEX_HOME/skills/gitea/SKILL.md` is really there —
    // invokes the staged `post_comment.py`, which POSTs to the loopback forge. Then it
    // replays the documented event stream, so the fire's `run.log` and `trace.jsonl`
    // show what an attached `afkd top` would.
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = forge();
    // (a) prove the staged skill is present in the fire's own codex home — not merely
    // that the stub knew where a skill lived; (b) run it FROM that staged path;
    // (c) replay the documented stream.
    let stub = stub_codex_dir(&format!(
        "test -f \"$CODEX_HOME/skills/gitea/SKILL.md\" || {{ echo \"no staged skill under $CODEX_HOME\" 1>&2; exit 3; }}\n\
         \"{py}\" \"$CODEX_HOME/skills/gitea/post_comment.py\" \"{COMMENT}\" || exit 1\n\
         printf '%s\\n' '{THREAD_STARTED}' '{ITEM_STARTED}' '{ITEM_COMPLETED}' '{TURN_COMPLETED}'",
        py = python3_path().display(),
    ));
    let dir = dir_for_pipeline(&forge);

    let host_path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{host_path}", stub.path().display());
    let child = spawn_headless_with_env(dir.path(), &[], &[("PATH", &path)]);
    let appeared = wait_for(&dir.path().join(DONE), Duration::from_secs(20));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        appeared,
        "the codex fire never completed; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    // The skill really ran, from the staged copy in the fire's codex home.
    assert!(
        forge.saw_body("POST", "/issues/1/comments", COMMENT),
        "the codex agent reached its staged skill, which POSTed the comment"
    );

    let logs: Vec<String> = run_logs(dir.path(), "worker")
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    let log = logs.concat();
    assert!(
        log.contains("デプロイ done"),
        "the decoded agent message reaches the service log:\n{log}"
    );
    assert!(
        log.contains("  - commented on the issue"),
        "every physical line of a multi-line message is framed:\n{log}"
    );
    assert!(
        log.contains("tool: command_execution(bash -lc ls)"),
        "the started item is narrated as a tool line:\n{log}"
    );
    assert!(
        !log.contains(r#"{"type":"turn.completed""#),
        "no raw event frame reaches the log:\n{log}"
    );
    let ok_line = log
        .lines()
        .find(|l| l.contains("[OK]") && l.contains("run_agent: codexer"))
        .unwrap_or_else(|| panic!("no [OK] run_agent line in:\n{log}"))
        .to_string();
    assert!(
        ok_line.contains("24885 tok"),
        "the [OK] line carries the token total: {ok_line}"
    );
    assert!(
        !ok_line.contains('$') && !ok_line.contains("turns"),
        "codex reports no cost and no turn count, so neither is narrated: {ok_line}"
    );

    // The tree surface: the started/completed item pair became a `Tool` node in the
    // fire's trace, the same bytes an attached client folds.
    let traces: Vec<String> = run_traces(dir.path(), "worker")
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    let trace = traces.concat();
    assert!(
        trace.contains("command_execution"),
        "the tool item is projected into the run tree:\n{trace}"
    );
}
