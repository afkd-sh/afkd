//! End-to-end trigger hooks (lang-v2 §13.8, ADR-0083 step 17): the real `afkd` binary on a
//! v2 config whose `service(kanban)` fills the four hook slots of a proto 2 plugin's main
//! trigger kind, driven by a headless daemon over the real plugin wire.
//!
//! The plugin, `@acme/kanban`, is a shell script that records every request line it is sent
//! and answers by content, so the record is exactly what crossed the pipe, in order: each
//! hook's plugin actions as `call` requests, placed against the plugin's own claim
//! (`poll`), its `classify` and its `finish`. Four units cross it — one whose `on_claim`
//! fails, one clean whose `on_done` fails, one failed and one parked — so each hook's
//! moment and each failure rule is read off one run.
//!
//! A third test passes a handle of the wrong type, which `validate` refuses at load, and a
//! gated fourth runs a hook under the service's `env` and `sandbox`, where bwrap and
//! unprivileged user namespaces are usable.

mod common;

use std::path::Path;

use common::*;

/// `@acme/kanban`'s proto 2 manifest: the handle types `Card` and `Pull_Request`; a
/// claiming main trigger kind `card`, its `on_run` and four hooks each passed a `Card`; a
/// claiming `pr` kind passed a `Pull_Request`; three actions, each taking the `Card` it acts
/// on first; and one value.
const MANIFEST: &str = r#"name = "@acme/kanban"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-kanban"
exec = "afkd-kanban"

[[handle]]
name = "Card"
field = [ { name = "title", type = "string" }, { name = "url", type = "string" } ]

[[handle]]
name = "Pull_Request"
field = [ { name = "number", type = "int" } ]

[[kind]]
name = "card"
role = "trigger"
main = true
claims = true

  [[kind.setting]]
  name = "board"
  type = "string"
  required = true

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "card", type = "Card" } ]

  [[kind.slot]]
  name = "on_claim"
  when = "pre"
  param = [ { name = "run", type = "afkd.Run" }, { name = "card", type = "Card" } ]

  [[kind.slot]]
  name = "on_done"
  when = "post"
  param = [
    { name = "run", type = "afkd.Run" },
    { name = "card", type = "Card" },
    { name = "outcome", type = "afkd.Outcome" },
  ]

  [[kind.slot]]
  name = "on_park"
  when = "post"
  param = [
    { name = "run", type = "afkd.Run" },
    { name = "card", type = "Card" },
    { name = "outcome", type = "afkd.Outcome" },
  ]

  [[kind.slot]]
  name = "on_fail"
  when = "post"
  param = [
    { name = "run", type = "afkd.Run" },
    { name = "card", type = "Card" },
    { name = "outcome", type = "afkd.Outcome" },
  ]

[[kind]]
name = "pr"
role = "trigger"
claims = true

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "pr", type = "Pull_Request" } ]

  [[kind.slot]]
  name = "on_claim"
  when = "pre"
  param = [ { name = "run", type = "afkd.Run" }, { name = "pr", type = "Pull_Request" } ]

[[action]]
name = "add_member"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "member"
  type = "string"
  required = true

[[action]]
name = "move_to"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "list"
  type = "string"
  required = true

  [[action.param]]
  name = "at"
  type = "enum"
  values = ["top", "bottom"]
  named_only = true
  default = "top"

[[action]]
name = "comment"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "text"
  type = "string"
  required = true

[[value]]
name = "me"
type = "string"
"#;

/// The plugin's `hello` reply: proto 2, the two optional calls it answers, and its `me`.
const HELLO: &str =
    r#"{"ok":true,"proto":2,"calls":["release","classify"],"values":{"me":"afkd-bot ✓"}}"#;

/// The v2 config: `develop` fills all four hooks, or the three post-run ones when
/// `on_claim` is false, each naming the parameters its kind passes (lang-v2 §12.6) and
/// passing the card it is handed to each action. `on_run` records the unit it ran for,
/// from the unit's environment and from the item it is passed, into `ran.txt` and fails
/// for a unit whose environment says so. Each post-run hook's comment names the item's key
/// and the outcome it is passed.
fn config(home: &Path, on_claim: bool) -> String {
    let claim = if on_claim {
        "  on_claim(run, card) {\n    kanban.add_member(card, kanban.me)\n    kanban.move_to(card, \"In Progress — 進行中 ✓\", at=top)\n  }\n"
    } else {
        ""
    };
    format!(
        r#"package main

import "@acme/kanban"

develop :: service(kanban) {{
  board         "https://kanban.example/b/42/看板"
  poll_interval 100ms
  max_attempts  1

{claim}  on_run(run, card) {{
    $ echo ran $KANBAN_KEY #{{card.id}} >> '{ran}'
    $ test "$KANBAN_FATE" != fail
  }}
  on_done(run, card, outcome) {{
    kanban.comment(card, "landed ✓ — 着地 #{{card.key}} ok=#{{outcome.ok}}")
  }}
  on_fail(_, card, outcome) {{
    kanban.comment(card, "failed — 失敗 #{{card.key}} ok=#{{outcome.ok}}: #{{outcome.error}}")
  }}
  on_park(run, card, outcome) {{
    kanban.comment(card, "parked ✓ #{{card.key}} ok=#{{outcome.ok}} error=#{{outcome.error}}")
  }}
}}
"#,
        ran = home.join("ran.txt").display(),
    )
}

/// The plugin's executable: it logs every request to `calls.jsonl`, hands `units` out on
/// its first polls, each with its key as `KANBAN_KEY` in its environment and the third
/// with `KANBAN_FATE=fail` too, and is idle
/// after, counting polls in a file so a restarted child would carry on where the last left
/// off. Its `call` answers by action and the key of the card it names, the one `"key"` in
/// the request: `add_member` refuses `kanban:1`, `comment` refuses `kanban:2`, everything
/// else is done, and the `comment` for `last` also touches `done.marker`. `classify` parks
/// `kanban:4` and otherwise keeps afkd's own verdict.
fn exec(home: &Path, units: &[&str], last: &str) -> String {
    let mut polls = String::new();
    for (i, key) in units.iter().enumerate() {
        let env = if *key == "kanban:3" {
            serde_json::json!({"KANBAN_KEY": key, "KANBAN_FATE": "fail"})
        } else {
            serde_json::json!({"KANBAN_KEY": key})
        };
        let id = key.trim_start_matches("kanban:");
        let unit = serde_json::json!({"fire": true, "unit": {"id": id, "key": key, "env": env}});
        polls.push_str(&format!("      {}) reply '{unit}' ;;\n", i + 1));
    }
    format!(
        r#"#!/bin/sh
dir='{dir}'
reply() {{ printf '%s\n' "$1"; }}
field() {{ printf '%s\n' "$request" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }}
while IFS= read -r request; do
  printf '%s\n' "$request" >> "$dir/calls.jsonl"
  call=$(printf '%s\n' "$request" | sed -n 's/^{{"call":"\([a-z_]*\)".*/\1/p')
  case "$call" in
    hello) reply '{HELLO}' ;;
    poll)
      n=$(( $(cat "$dir/polls" 2>/dev/null || echo 0) + 1 ))
      echo "$n" > "$dir/polls"
      case "$n" in
{polls}      *) reply '{{"fire":false}}' ;;
      esac ;;
    call)
      case "$(field action):$(field key)" in
        add_member:kanban:1) reply '{{"ok":false,"error":"no such member — 監視"}}' ;;
        comment:kanban:2) reply '{{"ok":false,"error":"board is read-only"}}' ;;
        comment:{last}) reply '{{"ok":true}}'; touch "$dir/done.marker" ;;
        *) reply '{{"ok":true}}' ;;
      esac ;;
    classify)
      case "$(field key)" in
        kanban:4) reply '{{"outcome":"park"}}' ;;
        *) reply "{{\"outcome\":\"$(field outcome)\"}}" ;;
      esac ;;
    release) reply '{{"released":true}}' ;;
    *) reply '{{"ok":true}}' ;;
  esac
done
"#,
        dir = home.display(),
    )
}

/// `(stdout, stderr, code)` of one subcommand run under `dir`.
fn run(dir: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let out = run_subcommand_args(dir, args);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// Make `path` runnable.
fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

/// A home holding `@acme/kanban` running [`exec`] and the [`config`].
fn home_with(units: &[&str], last: &str, on_claim: bool) -> tempfile::TempDir {
    home_configured(units, last, |home| config(home, on_claim))
}

/// A home holding `@acme/kanban` running [`exec`], and the config `config` writes for it.
fn home_configured(
    units: &[&str],
    last: &str,
    config: impl FnOnce(&Path) -> String,
) -> tempfile::TempDir {
    let home = tempfile::TempDir::new().expect("tempdir");
    std::fs::create_dir_all(config_dir(home.path())).expect("mk the config dir");
    std::fs::write(daemon_afkd(home.path()), config(home.path())).expect("write config");
    let plugin = plugins_root(home.path()).join("@acme").join("kanban");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), MANIFEST).expect("write the manifest");
    let exec_path = plugin.join("afkd-kanban");
    std::fs::write(&exec_path, exec(home.path(), units, last)).expect("write the plugin");
    set_executable(&exec_path);
    home
}

/// Every request the plugin received, decoded, in order.
fn recorded(home: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(home.join("calls.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("the request is one JSON line"))
        .collect()
}

/// A request projected to what the order is asserted on: `call`, then the `action`, the
/// unit's `key` — for a `call`, the key of the card it names, since it names no unit — and
/// the `outcome` it carries, where it has them.
fn step(request: &serde_json::Value) -> String {
    let mut out = request["call"].as_str().unwrap_or_default().to_string();
    let key = match request["call"] == "call" {
        true => &request["args"]["card"]["key"],
        false => &request["key"],
    };
    for value in [&request["action"], key, &request["outcome"]] {
        if let Some(value) = value.as_str() {
            out.push(' ');
            out.push_str(value);
        }
    }
    out
}

/// The record up to its last non-`poll` request — the idle polls after the last unit
/// depend only on how fast the drain lands.
fn worked(requests: &[serde_json::Value]) -> Vec<String> {
    let end = requests
        .iter()
        .rposition(|r| r["call"] != "poll")
        .map_or(0, |i| i + 1);
    requests[..end].iter().map(step).collect()
}

/// Everything the daemon said about its services: its stderr, its log and every run log.
fn narration(home: &Path, stderr: &[u8]) -> String {
    let mut all = String::from_utf8_lossy(stderr).into_owned();
    all.push_str(&std::fs::read_to_string(daemon_log(home)).unwrap_or_default());
    for log in run_logs(home, "develop") {
        all.push_str(&std::fs::read_to_string(log).unwrap_or_default());
    }
    all
}

#[test]
fn trigger_hooks_run_at_their_moments_and_call_plugin_actions() {
    let units = ["kanban:1", "kanban:2", "kanban:3", "kanban:4"];
    let home = home_with(&units, "kanban:4", true);
    let dir = home.path();

    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(
        code,
        Some(0),
        "the v2 config with its hooks loads:\n{out}{err}"
    );

    let daemon = run_observing(dir, "done.marker");
    let said = narration(dir, &daemon.stderr);
    assert_eq!(
        daemon.status.code(),
        Some(0),
        "graceful drain exits 0:\n{said}"
    );

    let requests = recorded(dir);
    assert_eq!(
        worked(&requests),
        [
            "hello",
            "poll",
            // kanban:1: `on_claim` runs after the plugin's claim; its first action is
            // refused, so its second never runs, the claim is released, and nothing
            // else — no attempt, no `classify`, no `finish` — happens for it.
            "call add_member kanban:1",
            "release kanban:1",
            "poll",
            // kanban:2: `on_claim`, the run, `finish`, then `on_done` — whose refused
            // comment changes nothing.
            "call add_member kanban:2",
            "call move_to kanban:2",
            "classify kanban:2 clean",
            "finish kanban:2 clean",
            "call comment kanban:2",
            "poll",
            // kanban:3 fails its run: `on_fail` after its `finish`.
            "call add_member kanban:3",
            "call move_to kanban:3",
            "classify kanban:3 failed",
            "finish kanban:3 failed",
            "call comment kanban:3",
            "poll",
            // kanban:4's run is clean by afkd's verdict, and the plugin's `classify`
            // parks it: `on_park` after its `finish`.
            "call add_member kanban:4",
            "call move_to kanban:4",
            "classify kanban:4 clean",
            "finish kanban:4 park",
            "call comment kanban:4",
        ],
        "{requests:#?}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("ran.txt")).expect("the runs wrote ran.txt"),
        "ran kanban:2 2\nran kanban:3 3\nran kanban:4 4\n",
        "on_run never started for kanban:1"
    );

    let calls: Vec<&serde_json::Value> = requests.iter().filter(|r| r["call"] == "call").collect();
    // Each action by the manifest's own name, its arguments bound: the card `on_claim` was
    // handed, as the item the plugin handed over, first; a value read into a positional; a
    // named enum word; and the `at` default filled.
    assert_eq!(
        calls[0]["args"],
        serde_json::json!({"card": {"id": "1", "key": "kanban:1"}, "member": "afkd-bot ✓"})
    );
    assert_eq!(
        calls[2]["args"],
        serde_json::json!({
            "card": {"id": "2", "key": "kanban:2"},
            "list": "In Progress — 進行中 ✓",
            "at": "top",
        })
    );
    // A `call` names no unit of its own: what it acts on is its card.
    for call in &calls {
        assert_eq!(call.get("key"), None, "{call}");
    }
    // Each post-run hook's comment goes out against the card its slot was passed, and names
    // the item and the outcome that slot was passed: `on_park` is ok, `on_fail` is not and
    // says why, in the run's own fault.
    let comment = |i: usize| {
        (
            calls[i]["args"]["card"]["key"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            calls[i]["args"]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )
    };
    assert_eq!(
        comment(3),
        ("kanban:2".into(), "landed ✓ — 着地 kanban:2 ok=true".into())
    );
    let (key, failed) = comment(6);
    assert_eq!(key, "kanban:3");
    assert!(
        failed.starts_with("failed — 失敗 kanban:3 ok=false: ")
            && failed.contains("daemon.afkd:")
            && failed.contains("exit status 1"),
        "on_fail is passed the run's fault: {failed:?}"
    );
    assert_eq!(
        comment(9),
        ("kanban:4".into(), "parked ✓ kanban:4 ok=true error=".into())
    );

    // The failed `on_done` is logged, and the outcome it followed stands.
    assert!(
        said.contains("on_done failed for kanban:2")
            && said.contains("@acme/kanban.comment: board is read-only"),
        "the failed on_done is logged:\n{said}"
    );
    assert!(
        said.contains("on_claim failed for kanban:1")
            && said.contains("@acme/kanban.add_member: no such member — 監視"),
        "the failed on_claim is logged:\n{said}"
    );

    // The control: the same plugin and tree without `on_claim`, handing out kanban:1 alone,
    // runs it and releases nothing — so the release above was the hook's doing.
    let control = home_with(&["kanban:1"], "kanban:1", false);
    let daemon = run_observing(control.path(), "done.marker");
    assert_eq!(daemon.status.code(), Some(0));
    assert_eq!(
        std::fs::read_to_string(control.path().join("ran.txt")).expect("the run wrote ran.txt"),
        "ran kanban:1 1\n"
    );
    let requests = recorded(control.path());
    assert_eq!(
        worked(&requests),
        [
            "hello",
            "poll",
            "classify kanban:1 clean",
            "finish kanban:1 clean",
            "call comment kanban:1",
        ],
        "{requests:#?}"
    );
}

/// A handle of another type than the action's is refused at load (lang-v2 §5.9, §16.3):
/// `reviews` hands its `on_claim`'s `kanban.Pull_Request` to `move_to`, which takes the
/// `kanban.Card` it acts on. `validate` says so, at the argument, and the daemon never runs.
#[test]
fn passing_a_handle_of_the_wrong_type_is_a_load_error() {
    let home = home_configured(&["kanban:1"], "kanban:1", |_| {
        r#"package main

import "@acme/kanban"

reviews :: service(kanban.pr) {
  poll_interval 100ms

  on_claim(run, pr) {
    kanban.move_to(pr, "Review — 査読")
  }
  on_run(run, pr) {
    $ echo reviewing #{pr.key}
  }
}
"#
        .to_string()
    });
    let dir = home.path();

    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert_eq!(
        err,
        "daemon.afkd:9:20: error: expected kanban.Card, found kanban.Pull_Request\n    \
         kanban.move_to(pr, \"Review — 査読\")\n                   ^^\n",
        "{out}"
    );
    assert!(recorded(dir).is_empty(), "validate never spawns the plugin");
}

/// A service's `env` and `sandbox` cover every slot it has (lang-v2 §12.1), a trigger hook
/// included, and every sandbox binds the run's scratch dir read-write though its policy
/// never lists it. `develop` runs under `jail`, which grants only system dirs: its `on_run`
/// writes into its scratch dir both directly and inside a nested `with sandbox(quiet)`, its
/// `on_done` writes `$HOOK_TAG` into its own scratch dir and then tries to write outside
/// it, which the sandbox refuses.
#[test]
fn a_hook_runs_under_the_services_env_and_sandbox_and_every_sandbox_binds_scratch() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        format!(
            r##"package main

import "@acme/kanban"

jail :: sandbox {{
  read_only [ "/usr/", "/etc/" ]
  network   none
}}

quiet :: sandbox {{
  read_only [ "/usr/", "/etc/" ]
  network   none
}}

develop :: service(kanban) {{
  board         "https://kanban.example/b/42/看板"
  poll_interval 100ms
  max_attempts  1
  work_dir      "{work}"
  env           {{ HOOK_TAG: "hook ✓ 日本 'q'" }}
  sandbox       jail

  on_run(run, card) {{
    $ printf '%s\n' "$HOOK_TAG" > #{{run.scratch_dir}}/run.txt
    with sandbox(quiet) {{
      $ printf '%s\n' "$HOOK_TAG" > "$AFKD_SCRATCH_DIR/with.txt"
    }}
  }}
  on_done(run, card, outcome) {{
    $ printf '%s\n' "$HOOK_TAG" > "$AFKD_SCRATCH_DIR/hook-env.txt"
    escape := sh("touch '{outside}/escaped'")
    kanban.comment(card, "#{{card.key}} escaped=#{{escape.ok}}")
  }}
}}
"##,
            work = home.join("work").display(),
            outside = home.join("outside").display(),
        )
    });
    let dir = home.path();
    std::fs::create_dir_all(dir.join("work")).expect("mk the work dir");
    std::fs::create_dir_all(dir.join("outside")).expect("mk the outside dir");
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");
    if !sandbox_confinement_usable() {
        eprintln!(
            "SKIP a_hook_runs_under_the_services_env_and_sandbox: bwrap or unprivileged user \
             namespaces are unusable here; the always-on halves are \
             afkd_app's a_services_env_and_sandbox_cover_its_trigger_hooks and afkd-engine's \
             a_sandbox_omitting_scratch_still_binds_it"
        );
        return;
    }

    let daemon = run_observing(dir, "done.marker");
    let said = narration(dir, &daemon.stderr);
    assert_eq!(daemon.status.code(), Some(0), "{said}");

    // The attempt's own scratch dir holds all three files, each with the env value intact.
    let attempt = run_logs(dir, "develop")
        .into_iter()
        .filter_map(|log| log.parent().map(Path::to_path_buf))
        .find(|run| run.join("run.txt").is_file())
        .unwrap_or_else(|| panic!("no attempt wrote run.txt:\n{said}"));
    for file in ["run.txt", "with.txt", "hook-env.txt"] {
        assert_eq!(
            std::fs::read_to_string(attempt.join(file)).ok().as_deref(),
            Some("hook ✓ 日本 'q'\n"),
            "{file} in {}:\n{said}",
            attempt.display()
        );
    }
    // The hook ran inside the sandbox: its write outside the run's scratch dir failed.
    assert!(!dir.join("outside/escaped").exists(), "{said}");
    let comments: Vec<String> = recorded(dir)
        .iter()
        .filter(|r| r["call"] == "call")
        .map(|r| r["args"]["text"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(comments, ["kanban:1 escaped=false"], "{said}");
}
