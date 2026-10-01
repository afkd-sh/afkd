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
//!
//! The rest stop the daemon while a run is in flight. A graceful quit — SIGINT, or
//! `daemon.quit()` from another service — lets the run and its post-run hook finish and
//! starts no further attempt or poll. A service stop still cuts the run at its next
//! statement, and its `on_fail` still runs in full. Only a second interrupt cuts a hook.

mod common;

use std::path::Path;
use std::time::Duration;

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
        "  on_claim(run: afkd.Run, card: kanban.Card) {\n    kanban.add_member(card, kanban.me)\n    kanban.move_to(card, \"In Progress — 進行中 ✓\", at=top)\n  }\n"
    } else {
        ""
    };
    format!(
        r#"

import "@acme/kanban"

develop :: service(kanban) {{
  board         "https://kanban.example/b/42/看板"
  poll_interval 100ms
  max_attempts  1

{claim}  on_run(run: afkd.Run, card: kanban.Card) {{
    $ echo ran $KANBAN_KEY #{{card.id}} >> '{ran}'
    $ test "$KANBAN_FATE" != fail
  }}
  on_done(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {{
    kanban.comment(card, "landed ✓ — 着地 #{{card.key}} ok=#{{outcome.ok}}")
  }}
  on_fail(_: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {{
    kanban.comment(card, "failed — 失敗 #{{card.key}} ok=#{{outcome.ok}}: #{{outcome.error}}")
  }}
  on_park(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {{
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
        r#"

import "@acme/kanban"

reviews :: service(kanban.pr) {
  poll_interval 100ms

  on_claim(run: afkd.Run, pr: kanban.Pull_Request) {
    kanban.move_to(pr, "Review — 査読")
  }
  on_run(run: afkd.Run, pr: kanban.Pull_Request) {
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
            r##"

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

  on_run(run: afkd.Run, card: kanban.Card) {{
    $ printf '%s\n' "$HOOK_TAG" > #{{run.scratch_dir}}/run.txt
    with sandbox(quiet) {{
      $ printf '%s\n' "$HOOK_TAG" > "$AFKD_SCRATCH_DIR/with.txt"
    }}
  }}
  on_done(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {{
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

/// How long each barrier below waits before the test gives up on it.
const BUDGET: Duration = Duration::from_secs(10);

/// `name` under `home`, as the absolute path a fixture's shell line names.
fn at(home: &Path, name: &str) -> String {
    home.join(name).display().to_string()
}

/// The `on_run` line that hands control to the test: it records the attempt in
/// `ran.txt`, touches `started` and then blocks in the foreground until the test touches
/// `go`. One `$` line, so no statement boundary lies between `started` and the wait.
fn blocked_until_go(home: &Path) -> String {
    format!(
        "$ echo ran #{{card.key}} >> '{ran}'; touch '{started}'; while [ ! -e '{go}' ]; do sleep 0.05; done",
        ran = at(home, "ran.txt"),
        started = at(home, "started"),
        go = at(home, "go"),
    )
}

/// `develop`, a `service(kanban)` with `max_attempts`, its `on_run` blocked on `go` and
/// then running `tail`, plus the post-run `hooks`; then `extra` services beside it.
fn drain_config(home: &Path, max_attempts: u32, tail: &str, hooks: &str, extra: &str) -> String {
    format!(
        r#"

import "@acme/kanban"

develop :: service(kanban) {{
  board         "https://kanban.example/b/42/看板"
  poll_interval 100ms
  max_attempts  {max_attempts}

  on_run(run: afkd.Run, card: kanban.Card) {{
    {block}
{tail}  }}
{hooks}}}
{extra}"#,
        block = blocked_until_go(home),
    )
}

/// The `on_run` tail of the two "run to its end" tests: three more statements after the
/// wait — a binding, an `if` and a shell line writing `run_end.txt` — so a run cut at a
/// statement boundary leaves the file out.
fn run_to_end_tail(home: &Path) -> String {
    format!(
        "    note := \"after the quit — 終了後 ✓\"\n    if len(note) > 0 {{\n      $ printf '%s\\n' #{{note}} > '{run_end}'\n    }}\n",
        run_end = at(home, "run_end.txt"),
    )
}

/// An `on_done` writing `on_done.txt` and then commenting on the card (which touches
/// `done.marker` in the plugin).
fn on_done_hook(home: &Path) -> String {
    format!(
        "  on_done(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {{\n    $ echo done #{{card.key}} ok=#{{outcome.ok}} > '{on_done}'\n    kanban.comment(card, \"landed ✓ — 着地 #{{card.key}}\")\n  }}\n",
        on_done = at(home, "on_done.txt"),
    )
}

/// An `on_fail` writing the run's error to `on_fail.txt`, then moving the card to
/// `Backlog` and commenting on it — an action reaching the plugin after the run is cut —
/// and touching `on_fail.done` last. The hook's own sentinel, not the plugin's
/// `done.marker`: a stopped service tears its plugin child down once the hook returns,
/// which can land between the plugin's reply and its touch.
fn on_fail_hook(home: &Path) -> String {
    format!(
        "  on_fail(_: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {{\n    $ echo #{{outcome.error}} > '{on_fail}'\n    kanban.move_to(card, \"Backlog\", at=bottom)\n    kanban.comment(card, \"failed — 失敗 #{{card.key}}\")\n    $ touch '{done}'\n  }}\n",
        on_fail = at(home, "on_fail.txt"),
        done = at(home, "on_fail.done"),
    )
}

/// Whether any statement in `said` faulted `stopped` — the evaluator's cut, as
/// `<file>.afkd:<line>: stopped`, not the daemon's `service …: stopped` state line.
fn faulted_stopped(said: &str) -> bool {
    said.lines()
        .any(|line| line.contains(".afkd:") && line.contains(": stopped"))
}

/// Every request the plugin received, as [`step`]s — **not** [`worked`], which trims the
/// trailing polls a "nothing new starts" assertion is about.
fn every_step(home: &Path) -> Vec<String> {
    recorded(home).iter().map(step).collect()
}

/// Assert `develop` handed one unit to its run and the run then finished: `ran.txt` has
/// exactly one line, so no second attempt started.
fn assert_one_attempt(home: &Path, said: &str) {
    assert_eq!(
        std::fs::read_to_string(home.join("ran.txt"))
            .ok()
            .as_deref(),
        Some("ran kanban:1\n"),
        "one attempt, no retry:\n{said}"
    );
}

/// Touch `go`, releasing the run blocked in [`blocked_until_go`].
fn release_the_run(home: &Path) {
    std::fs::write(home.join("go"), "").expect("touch go");
}

/// A graceful quit lands while `on_run` is blocked: every statement after the wait still
/// runs, `finish` goes out, `on_done` runs in full and its comment reaches the plugin, and
/// only then does the daemon exit 0. Nothing new starts: no poll follows the run.
#[test]
fn a_graceful_quit_lets_the_run_in_flight_and_its_on_done_finish() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        drain_config(home, 1, &run_to_end_tail(home), &on_done_hook(home), "")
    });
    let dir = home.path();
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = spawn_headless_streaming(dir, &[]);
    assert!(
        wait_for(&dir.join("started"), BUDGET),
        "the run never started"
    );
    daemon.signal(libc::SIGINT);
    assert!(
        daemon.wait_for_stderr_line(DRAIN_NOTICE, BUDGET),
        "the drain never began"
    );
    release_the_run(dir);
    let out = daemon.reap(BUDGET);
    let said = narration(dir, &out.stderr);

    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0:\n{said}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("run_end.txt"))
            .ok()
            .as_deref(),
        Some("after the quit — 終了後 ✓\n"),
        "the run ran to its end after the quit:\n{said}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("on_done.txt"))
            .ok()
            .as_deref(),
        Some("done kanban:1 ok=true\n"),
        "on_done ran after the quit:\n{said}"
    );
    assert_one_attempt(dir, &said);
    assert_eq!(
        every_step(dir),
        [
            "hello",
            "poll",
            "classify kanban:1 clean",
            "finish kanban:1 clean",
            "call comment kanban:1",
        ],
        "on_done's action reached the plugin and nothing was polled after:\n{said}"
    );
    assert!(
        !faulted_stopped(&said),
        "nothing faulted `stopped`:\n{said}"
    );
}

/// **A quit from another service.** `quitter` calls `daemon.quit()` while `develop`'s run is
/// in flight: the run carries on through its last
/// statement and its `on_done`, and the daemon exits 0 after them.
#[test]
fn daemon_quit_from_another_service_lets_the_run_in_flight_finish() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        let quitter = format!(
            r#"
quitter :: service(interval) {{
  every 100ms

  on_run(run: afkd.Run) {{
    if fs.is_file("{started}") && !fs.is_file("{sent}") {{
      $ touch '{sent}'
      daemon.quit()
    }}
  }}
}}
"#,
            started = at(home, "started"),
            sent = at(home, "quit_sent"),
        );
        drain_config(
            home,
            1,
            &run_to_end_tail(home),
            &on_done_hook(home),
            &quitter,
        )
    });
    let dir = home.path();
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = spawn_headless_streaming(dir, &[]);
    assert!(
        daemon.wait_for_stderr_line(DRAIN_NOTICE, BUDGET),
        "daemon.quit() never began the drain"
    );
    assert!(dir.join("started").exists(), "the quit landed mid-run");
    release_the_run(dir);
    let out = daemon.reap(BUDGET);
    let said = narration(dir, &out.stderr);

    assert_eq!(out.status.code(), Some(0), "daemon.quit() exits 0:\n{said}");
    assert!(dir.join("quit_sent").exists());
    assert_eq!(
        std::fs::read_to_string(dir.join("run_end.txt"))
            .ok()
            .as_deref(),
        Some("after the quit — 終了後 ✓\n"),
        "the run ran to its end after the quit:\n{said}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("on_done.txt"))
            .ok()
            .as_deref(),
        Some("done kanban:1 ok=true\n"),
        "on_done ran after the quit:\n{said}"
    );
    assert_one_attempt(dir, &said);
    assert_eq!(
        every_step(dir),
        [
            "hello",
            "poll",
            "classify kanban:1 clean",
            "finish kanban:1 clean",
            "call comment kanban:1",
        ],
        "{said}"
    );
}

/// An attempt that fails during a drain is the deciding one, though the unit has two more
/// to spend: no retry starts, `finish` reports it failed, and `on_fail` runs every
/// statement — its file, its `move_to` and its comment all land.
#[test]
fn an_attempt_failing_in_a_drain_gets_no_retry_and_on_fail_runs_in_full() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        drain_config(
            home,
            3,
            "    fail \"cut short ✗\"\n",
            &on_fail_hook(home),
            "",
        )
    });
    let dir = home.path();
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = spawn_headless_streaming(dir, &[]);
    assert!(
        wait_for(&dir.join("started"), BUDGET),
        "the run never started"
    );
    daemon.signal(libc::SIGINT);
    assert!(
        daemon.wait_for_stderr_line(DRAIN_NOTICE, BUDGET),
        "the drain never began"
    );
    release_the_run(dir);
    let out = daemon.reap(BUDGET);
    let said = narration(dir, &out.stderr);

    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0:\n{said}"
    );
    assert_one_attempt(dir, &said);
    let error = std::fs::read_to_string(dir.join("on_fail.txt")).unwrap_or_default();
    assert!(
        error.contains("cut short ✗"),
        "on_fail is passed the attempt's own fault: {error:?}\n{said}"
    );
    assert_eq!(
        every_step(dir),
        [
            "hello",
            "poll",
            "classify kanban:1 failed",
            "finish kanban:1 failed",
            "call move_to kanban:1",
            "call comment kanban:1",
        ],
        "{said}"
    );
    assert!(
        dir.join("on_fail.done").exists(),
        "on_fail ran in full:\n{said}"
    );
    assert!(
        !faulted_stopped(&said),
        "nothing faulted `stopped`:\n{said}"
    );
}

/// A service stop mid-run still cuts the run at its next statement: the shell line after
/// the wait never runs. The cut attempt is the deciding one, though the unit has a second
/// to spend, and `on_fail` runs in full with the fault `stopped`, so the card lands where
/// `on_fail` puts it.
///
/// `stopper` sends the stop with a bounded wait, which times out — `develop` cannot settle
/// while its run is blocked — and only then touches `go`. The timeout is the barrier that
/// the supervisor has dispatched the stop before the run moves on.
#[test]
fn a_service_stop_cuts_the_run_and_on_fail_runs_in_full() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        let tail = format!("    $ touch '{after}'\n", after = at(home, "after.txt"));
        let stopper = format!(
            r#"
stopper :: service(interval) {{
  every 100ms

  on_run(run: afkd.Run) {{
    if fs.is_file("{started}") && !fs.is_file("{sent}") {{
      $ touch '{sent}'
      r := daemon.stop(develop, wait=true, timeout=1s)
      $ echo #{{r.ok}} > '{go}'
    }}
  }}
}}
"#,
            started = at(home, "started"),
            sent = at(home, "stop_sent"),
            go = at(home, "go"),
        );
        drain_config(home, 2, &tail, &on_fail_hook(home), &stopper)
    });
    let dir = home.path();
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = run_observing(dir, "on_fail.done");
    let said = narration(dir, &daemon.stderr);

    assert_eq!(daemon.status.code(), Some(0), "{said}");
    assert_eq!(
        std::fs::read_to_string(dir.join("go")).ok().as_deref(),
        Some("false\n"),
        "the stop's wait timed out while the run was blocked:\n{said}"
    );
    assert!(
        !dir.join("after.txt").exists(),
        "the run was cut at its next statement:\n{said}"
    );
    assert_one_attempt(dir, &said);
    let error = std::fs::read_to_string(dir.join("on_fail.txt")).unwrap_or_default();
    assert!(
        error.trim_end().ends_with("stopped"),
        "on_fail is passed the cut: {error:?}\n{said}"
    );
    let steps = every_step(dir);
    let finish = steps
        .iter()
        .position(|s| s == "finish kanban:1 failed")
        .unwrap_or_else(|| panic!("no failed finish: {steps:?}\n{said}"));
    assert_eq!(
        steps[finish..],
        [
            "finish kanban:1 failed",
            "call move_to kanban:1",
            "call comment kanban:1"
        ],
        "{said}"
    );
}

/// A hook runs under a live stop that a drain does not reach, so its foreground
/// `sleep 30` holds the graceful drain; the second interrupt still kills it, and the
/// daemon exits 130 well inside the hook's nominal 30s.
#[test]
fn a_force_quit_still_kills_a_running_hook() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        format!(
            r#"

import "@acme/kanban"

develop :: service(kanban) {{
  board         "https://kanban.example/b/42/看板"
  poll_interval 100ms
  max_attempts  1

  on_run(run: afkd.Run, card: kanban.Card) {{
    $ echo ran #{{card.key}} >> '{ran}'
  }}
  on_done(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {{
    $ touch '{hook_started}'; sleep 30
    $ touch '{hook_end}'
  }}
}}
"#,
            ran = at(home, "ran.txt"),
            hook_started = at(home, "hook.started"),
            hook_end = at(home, "hook.end"),
        )
    });
    let dir = home.path();
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = spawn_headless_streaming(dir, &[]);
    assert!(
        wait_for(&dir.join("hook.started"), BUDGET),
        "on_done never started"
    );
    daemon.signal(libc::SIGINT);
    assert!(
        daemon.wait_for_stderr_line(DRAIN_NOTICE, BUDGET),
        "the drain never began"
    );
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(BUDGET);
    let said = narration(dir, &out.stderr);

    assert_eq!(
        out.status.code(),
        Some(130),
        "a force quit exits 130:\n{said}"
    );
    assert!(
        !dir.join("hook.end").exists(),
        "the force quit cut the hook:\n{said}"
    );
}
