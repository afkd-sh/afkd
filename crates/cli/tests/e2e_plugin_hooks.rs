//! End-to-end trigger hooks (reference §11.9, ADR-0083): the real `afkd` binary on a
//! config whose `service(kanban)` fills the four hook slots of a proto 2 plugin's main
//! trigger kind, driven by a headless daemon over the real plugin wire.
//!
//! The plugin, `@acme/kanban`, is a shell script that records every request line it is
//! sent and answers by content, so the record is exactly what crossed the pipe, in order:
//! each hook's plugin actions as `call` requests, placed against the plugin's own claim
//! (`poll`), its `classify` and its `finish`. Four units cross it — one whose `on_claim`
//! fails, one clean whose `on_done` fails, one failed and one parked — so each hook's
//! moment and each failure rule is read off one run. Its manifest declares the handle type
//! `kanban.Card`, the slots' signatures and every action's `card: Card` first (reference
//! §2.10, §10.3, §11.9): each hook passes the card it is handed to its actions, so every
//! `call` names its item as that card, and each comment reads the item and outcome its slot
//! is passed, so what afkd handed each slot crosses the pipe too.
//!
//! The rest stop the daemon or the service while a run is in flight. A graceful quit
//! (SIGINT) and a service stop (`afk stop`, or `afkd.stop` from another service) both
//! drain: the run and its post-run hook finish, no further attempt or poll starts, and a
//! stop's `on_stop` runs in full. Only an abandon (`e2e_control.rs`) cuts a run, and only a
//! second interrupt cuts a hook.

use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use crate::common::*;

/// `@acme/kanban`'s proto 2 manifest: the handle types `Card` and `Pull_Request`; a
/// claiming main trigger kind `card`, its `on_run` and four hooks each passed a `Card`; a
/// claiming `pr` kind passed a `Pull_Request`; and three actions, each taking the `Card` it
/// acts on first, `add_member`'s `member` defaulting to the bot as the real tracker's
/// defaults to its token's own member.
const MANIFEST: &str = r#"name = "@acme/kanban"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-kanban"
exec = "afkd-kanban"

[[handle]]
name = "Card"
field = [ { name = "title", type = "str" }, { name = "url", type = "str" } ]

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
  type = "str"
  required = true

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "card", type = "Card" } ]

  [[kind.slot]]
  name = "on_claim"
  when = "pre"
  param = [ { name = "card", type = "Card" } ]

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
  param = [ { name = "pr", type = "Pull_Request" } ]

[[action]]
name = "add_member"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "member"
  type = "str"
  default = "afkd-bot ✓"

[[action]]
name = "move_to"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "list"
  type = "str"
  required = true

  [[action.param]]
  name = "at"
  type = "enum"
  values = ["Top", "Bottom"]
  named_only = true
  default = "Top"

[[action]]
name = "comment"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "text"
  type = "str"
  required = true
"#;

/// The plugin's `hello` reply: proto 2 and the two optional calls it answers. Its `values`
/// is what a plugin written before values went still sends, ignored like any unknown key:
/// the reply arms all the same.
const HELLO: &str =
    r#"{"ok":true,"proto":2,"calls":["release","classify"],"values":{"me":"afkd-bot ✓"}}"#;

/// [`HELLO`], also asking for the per-attempt `attempt_failed` mark — which [`exec`] holds
/// until the test touches `go2`, so a test can land a stop between two attempts.
const HELLO_MARKS: &str = r#"{"ok":true,"proto":2,"calls":["release","classify","attempt_failed"],"values":{"me":"afkd-bot ✓"}}"#;

/// The config: `develop` fills all four hooks, or the three post-run ones when
/// `on_claim` is false, each naming the parameters its kind passes (reference §10.3) and
/// passing the card it is handed to each action. `on_run` records the unit it ran for,
/// from the unit's environment and from the item it is passed, into `ran.txt` and fails
/// for a unit whose environment says so. Each post-run hook's comment names the item's key
/// and the outcome it is passed. Each action's error is checked and fails its hook, naming
/// the action, since no call fails the run by itself (§4.13).
fn config(home: &Path, on_claim: bool) -> String {
    let claim = if on_claim {
        "  on_claim proc(card: kanban.Card) {\n    match kanban.add_member(card) {\n      Ok() => { }\n      Err(added) => fail(\"@acme/kanban.add_member: #{added.message}\")\n    }\n    match kanban.move_to(card, \"In Progress — 進行中 ✓\", at=Top) {\n      Ok() => { }\n      Err(moved) => fail(\"@acme/kanban.move_to: #{moved.message}\")\n    }\n  }\n"
    } else {
        ""
    };
    format!(
        r#"import "afkd"; import "std:bool"

import "@acme/kanban"

develop :: service(kanban) {{
  board        "https://kanban.example/b/42/看板"
  every        100ms
  max_attempts 1

{claim}  on_run proc(run: afkd.Run, card: kanban.Card) {{
    $ echo ran $KANBAN_KEY #{{card.id}} >> '{ran}'
    $ test "$KANBAN_FATE" != fail
  }}
  on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {{
    match kanban.comment(card, "landed ✓ — 着地 #{{card.key}} ok=#{{bool.to_str(outcome.error == nil)}}") {{
      Ok() => {{ }}
      Err(err) => fail("@acme/kanban.comment: #{{err.message}}")
    }}
  }}
  on_fail proc(_: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {{
    mut why := ""
    if outcome.error != nil {{ why = outcome.error.message }}
    match kanban.comment(card, "failed — 失敗 #{{card.key}} ok=#{{bool.to_str(outcome.error == nil)}}: #{{why}}") {{
      Ok() => {{ }}
      Err(err) => fail("@acme/kanban.comment: #{{err.message}}")
    }}
  }}
  on_park proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {{
    mut why := ""
    if outcome.error != nil {{ why = outcome.error.message }}
    match kanban.comment(card, "parked ✓ #{{card.key}} ok=#{{bool.to_str(outcome.error == nil)}} error=#{{why}}") {{
      Ok() => {{ }}
      Err(err) => fail("@acme/kanban.comment: #{{err.message}}")
    }}
  }}
}}
"#,
        ran = home.join("ran.txt").display(),
    )
}

/// The plugin's executable: it logs every request to `calls.jsonl`, hands `units` out on
/// its first polls, each with its key as `KANBAN_KEY` in its environment, `kanban:3`
/// with `KANBAN_FATE=fail` too, and the `Card`'s [`fields`], and is idle
/// after, counting polls in a file so a restarted child would carry on where the last left
/// off. Its `call` answers by action and the key of the card it names, the one `"key"` in
/// the request: `add_member` refuses `kanban:1`, `comment` refuses `kanban:2`, everything
/// else is done, and the `comment` for `last` also touches `done.marker`. `classify` parks
/// `kanban:4` and otherwise keeps afkd's own verdict. It answers `hello` with `hello`; an
/// `attempt_failed` mark, sent only when `hello` asks for it, touches `between` and is
/// answered once the test touches `go2`. While `hold.poll` exists, a `poll` touches
/// `polling` and is answered once the test touches `go.poll`.
fn exec(home: &Path, units: &[&str], last: &str, hello: &str) -> String {
    exec_with_fields(home, units, last, hello, fields)
}

/// [`exec`], sending each unit the fields `fields_of` gives for its key.
fn exec_with_fields(
    home: &Path,
    units: &[&str],
    last: &str,
    hello: &str,
    fields_of: fn(&str) -> serde_json::Value,
) -> String {
    let mut polls = String::new();
    for (i, key) in units.iter().enumerate() {
        let env = if *key == "kanban:3" {
            serde_json::json!({"KANBAN_KEY": key, "KANBAN_FATE": "fail"})
        } else {
            serde_json::json!({"KANBAN_KEY": key})
        };
        let id = key.trim_start_matches("kanban:");
        let unit = serde_json::json!({
            "fire": true,
            "unit": {"id": id, "key": key, "env": env, "fields": fields_of(key)},
        });
        let _ = writeln!(polls, "      {}) reply '{unit}' ;;", i + 1);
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
    hello) reply '{hello}' ;;
    poll)
      if [ -e "$dir/hold.poll" ]; then
        touch "$dir/polling"
        while [ ! -e "$dir/go.poll" ]; do sleep 0.05; done
      fi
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
    attempt_failed)
      touch "$dir/between"
      while [ ! -e "$dir/go2" ]; do sleep 0.05; done
      reply '{{"ok":true}}' ;;
    *) reply '{{"ok":true}}' ;;
  esac
done
"#,
        dir = home.display(),
    )
}

/// The `Card` fields [`exec`] hands over with the unit keyed `key`: a wide-glyph `title`
/// carrying a `$(…)` a slot must not run, and a `url` — except for `kanban:5`, whose
/// plugin leaves its `title` out.
fn fields(key: &str) -> serde_json::Value {
    let id = key.trim_start_matches("kanban:");
    let url = format!("https://kanban.example/c/{id}");
    match key {
        "kanban:5" => serde_json::json!({"url": url}),
        _ => serde_json::json!({"title": title(key), "url": url}),
    }
}

/// The `Pull_Request` fields [`exec_with_fields`] hands over with the unit keyed `key`: its
/// `number`.
fn pull_request_fields(key: &str) -> serde_json::Value {
    let number: u64 = key
        .trim_start_matches("kanban:")
        .parse()
        .unwrap_or_default();
    serde_json::json!({"number": number})
}

/// The `title` [`fields`] sends for the card keyed `key`.
fn title(key: &str) -> String {
    format!(
        "Card {} — カード ✓ $(id)",
        key.trim_start_matches("kanban:")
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
    home_configured_with_hello(units, last, HELLO, config)
}

/// [`home_configured`], with the plugin answering `hello` with `hello`.
fn home_configured_with_hello(
    units: &[&str],
    last: &str,
    hello: &str,
    config: impl FnOnce(&Path) -> String,
) -> tempfile::TempDir {
    let home = tempfile::TempDir::new().expect("tempdir");
    std::fs::create_dir_all(config_dir(home.path())).expect("mk the config dir");
    std::fs::write(daemon_afk(home.path()), config(home.path())).expect("write config");
    let plugin = plugins_root(home.path()).join("@acme").join("kanban");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), MANIFEST).expect("write the manifest");
    let exec_path = plugin.join("afkd-kanban");
    write_executable(&exec_path, exec(home.path(), units, last, hello));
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
    let mut out = request["call"].as_str().unwrap_or_default().to_owned();
    let key = if request["call"] == "call" {
        &request["args"]["card"]["key"]
    } else {
        &request["key"]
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
        "the config with its hooks loads:\n{out}{err}"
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
    // A claim whose `on_claim` failed is released plainly, not marked handed back: the
    // plugin may treat it as a failed claim.
    let release = requests
        .iter()
        .find(|r| r["call"] == "release")
        .expect("kanban:1 was released");
    assert_eq!(
        release,
        &serde_json::json!({"call": "release", "key": "kanban:1"}),
        "{requests:#?}"
    );

    let calls: Vec<&serde_json::Value> = requests.iter().filter(|r| r["call"] == "call").collect();
    // Each action by the manifest's own name, its arguments bound: the card `on_claim` was
    // handed, as the item the plugin handed over, first; the `member` default filled, from
    // the service's own trigger child; a named enum value, as its member's name; and the
    // `at` default filled.
    assert_eq!(
        calls[0]["args"],
        serde_json::json!({"card": {"id": "1", "key": "kanban:1"}, "member": "afkd-bot ✓"})
    );
    assert_eq!(
        calls[2]["args"],
        serde_json::json!({
            "card": {"id": "2", "key": "kanban:2"},
            "list": "In Progress — 進行中 ✓",
            "at": "Top",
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
                .to_owned(),
            calls[i]["args"]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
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
            && failed.contains("daemon.afk:")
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

/// A kind that declares no `on_fail` of its own gets the service's: `service(kanban.pr)`'s
/// attempt faults, and its `on_fail proc(run, outcome)`, passed no item, runs once in that
/// attempt's kept dir with the run's fault. Its actions are plugin calls the hook makes none
/// of, so nothing crosses the pipe for it.
#[test]
fn a_kind_with_no_on_fail_gets_the_services_after_a_faulted_attempt() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let dir = home.path();
    let failed = dir.join("failed.txt");
    let config = format!(
        r#"import "afkd"

import "@acme/kanban"

reviews :: service(kanban.pr) {{
  every        100ms
  max_attempts 1

  on_run proc(run: afkd.Run, pr: kanban.Pull_Request) {{
    $ echo ran $KANBAN_KEY >> '{ran}'
    $ test "$KANBAN_FATE" != fail
  }}

  on_fail proc(run: afkd.Run, outcome: afkd.Outcome) {{
    if outcome.error != nil {{
      $ printf '%s|%s\n' #{{run.id}} #{{outcome.error.message}} >> '{failed}'
    }}
  }}
}}
"#,
        ran = dir.join("ran.txt").display(),
        failed = failed.display(),
    );
    std::fs::create_dir_all(config_dir(dir)).expect("mk the config dir");
    std::fs::write(daemon_afk(dir), config).expect("write config");
    let plugin = plugins_root(dir).join("@acme").join("kanban");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), MANIFEST).expect("write the manifest");
    write_executable(
        &plugin.join("afkd-kanban"),
        exec_with_fields(dir, &["kanban:3"], "kanban:3", HELLO, pull_request_fields),
    );

    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the service's on_fail loads:\n{out}{err}");

    let daemon = run_observing(dir, "failed.txt");
    let stderr = String::from_utf8_lossy(&daemon.stderr);
    assert_eq!(
        daemon.status.code(),
        Some(0),
        "graceful drain exits 0:\n{stderr}"
    );

    let written = std::fs::read_to_string(&failed).unwrap_or_default();
    let lines: Vec<&str> = written.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "once, for the one faulted attempt: {written}"
    );
    let (id, message) = lines[0].split_once('|').expect("run.id|message");
    let kept: Vec<String> = run_logs(dir, "reviews")
        .iter()
        .filter_map(|log| log.parent()?.file_name()?.to_str().map(str::to_owned))
        .collect();
    assert_eq!(kept, [id], "run.id names the kept attempt dir");
    assert!(
        message.contains("command failed"),
        "the run's fault: {message}"
    );
    let requests = recorded(dir);
    assert!(
        requests.iter().all(|request| request["call"] != "call"),
        "the hook made no plugin call: {requests:#?}"
    );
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
/// then running `tail`, plus the post-run `hooks`; then `extra` services beside it, with
/// the std imports all of it uses.
fn drain_config(home: &Path, max_attempts: u32, tail: &str, hooks: &str, extra: &str) -> String {
    let config = format!(
        r#"

import "@acme/kanban"

develop :: service(kanban) {{
  board        "https://kanban.example/b/42/看板"
  every        100ms
  max_attempts {max_attempts}

  on_run proc(run: afkd.Run, card: kanban.Card) {{
    {block}
{tail}  }}
{hooks}}}
{extra}"#,
        block = blocked_until_go(home),
    );
    format!("{}{config}", std_imports(&config))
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
        "  on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {{\n    $ echo done #{{card.key}} ok=#{{bool.to_str(outcome.error == nil)}} > '{on_done}'\n    _ = kanban.comment(card, \"landed ✓ — 着地 #{{card.key}}\")\n  }}\n",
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
        "  on_fail proc(_: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {{\n    if outcome.error != nil {{\n      $ echo #{{outcome.error.message}} > '{on_fail}'\n    }}\n    _ = kanban.move_to(card, \"Backlog\", at=Bottom)\n    _ = kanban.comment(card, \"failed — 失敗 #{{card.key}}\")\n    $ touch '{done}'\n  }}\n",
        on_fail = at(home, "on_fail.txt"),
        done = at(home, "on_fail.done"),
    )
}

/// Whether any statement in `said` faulted `stopped` — the evaluator's cut, as
/// `<file>.afk:<line>: stopped`, not the daemon's `service …: stopped` state line.
fn faulted_stopped(said: &str) -> bool {
    said.lines()
        .any(|line| line.contains(".afk:") && line.contains(": stopped"))
}

/// Every request the plugin received, as [`step`]s — **not** [`worked`], which trims the
/// trailing polls a "nothing new starts" assertion is about.
fn every_step(home: &Path) -> Vec<String> {
    recorded(home).iter().map(step).collect()
}

/// Asserts `develop` handed one unit to its run and the run then finished: `ran.txt` has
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

/// Touches `go`, releasing the run blocked in [`blocked_until_go`].
fn release_the_run(home: &Path) {
    std::fs::write(home.join("go"), "").expect("touch go");
}

/// **SIGINT.** A graceful quit lands while `on_run` is blocked: every statement after
/// the wait still runs, `finish` goes out, `on_done` runs in full and its comment reaches
/// the plugin, and only then does the daemon exit 0. Nothing new starts: no poll follows
/// the run.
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

/// An attempt that fails during a drain is the deciding one, though the unit has
/// two more to spend: no retry starts, `finish` reports it failed, and `on_fail` runs every
/// statement — its file, its `move_to` and its comment all land.
#[test]
fn an_attempt_failing_in_a_drain_gets_no_retry_and_on_fail_runs_in_full() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        drain_config(
            home,
            3,
            "    fail(\"cut short ✗\")\n",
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

/// An `on_stop` of three statements — a shell line writing `on_stop.txt`, a binding and an
/// `if`, and `on_stop.done` touched last — so a slot cut at a statement boundary, as a
/// cancelled token cuts it at its first, leaves the sentinel out.
fn on_stop_hook(home: &Path) -> String {
    format!(
        "  on_stop proc() {{\n    $ echo 'parked — 停止 ✓' > '{on_stop}'\n    note := \"on_stop ran to its end\"\n    if len(note) > 0 {{\n      $ touch '{done}'\n    }}\n  }}\n",
        on_stop = at(home, "on_stop.txt"),
        done = at(home, "on_stop.done"),
    )
}

/// `stopper`, beside `develop`: once `key` appears under `home` it sends `develop` a stop
/// with a bounded wait, which times out — `develop` cannot settle while it is held — and
/// only then writes whether the wait worked into `release`, letting `develop` move on. The
/// timeout is the barrier that the supervisor has dispatched the stop first.
fn stopper(home: &Path, key: &str, release: &str) -> String {
    format!(
        r#"stopper :: service(interval) {{
  every 100ms

  on_run proc(run: afkd.Run) {{
    if fs.is_file("{key}") && !fs.is_file("{sent}") {{
      $ touch '{sent}'
      match afkd.stop("develop", wait=true, timeout=1s) {{
        Ok() => $ echo true > '{release}'
        Err(_) => $ echo false > '{release}'
      }}
    }}
  }}
}}
"#,
        key = at(home, key),
        sent = at(home, "stop_sent"),
        release = at(home, release),
    )
}

/// Asserts `on_stop` ran every statement: its file is whole and its last line touched the
/// sentinel.
fn assert_on_stop_ran_in_full(home: &Path, said: &str) {
    assert_eq!(
        std::fs::read_to_string(home.join("on_stop.txt"))
            .ok()
            .as_deref(),
        Some("parked — 停止 ✓\n"),
        "on_stop ran:\n{said}"
    );
    assert!(
        home.join("on_stop.done").exists(),
        "on_stop ran to its end:\n{said}"
    );
}

/// `release`'s content, which [`stopper`] writes from its stop's `ok`.
fn stop_wait(home: &Path, release: &str) -> Option<String> {
    std::fs::read_to_string(home.join(release)).ok()
}

/// **A stop between attempts.** The first attempt fails at once and the drive is
/// held in the plugin's `attempt_failed` mark, between that attempt and the second; the
/// stop lands there. The second attempt never starts, the first decides the outcome, and
/// `on_fail` runs once with its fault — then `on_stop` runs in full.
#[test]
fn a_stop_between_attempts_starts_no_next_attempt_and_on_fail_runs_once() {
    let home = home_configured_with_hello(&["kanban:1"], "kanban:1", HELLO_MARKS, |home| {
        let hooks = format!("{}{}", on_fail_hook(home), on_stop_hook(home));
        let stopper = stopper(home, "between", "go2");
        drain_config(home, 2, "    fail(\"first attempt ✗\")\n", &hooks, &stopper)
    });
    let dir = home.path();
    // The run does not block: the hold is the plugin's, between the attempts.
    release_the_run(dir);
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = run_observing(dir, "on_stop.done");
    let said = narration(dir, &daemon.stderr);

    assert_eq!(daemon.status.code(), Some(0), "{said}");
    assert_eq!(
        stop_wait(dir, "go2").as_deref(),
        Some("false\n"),
        "the stop's wait timed out while the drive was held between attempts:\n{said}"
    );
    assert_one_attempt(dir, &said);
    let steps = every_step(dir);
    for once in ["attempt_failed kanban:1", "finish kanban:1 failed"] {
        assert_eq!(
            steps.iter().filter(|s| *s == once).count(),
            1,
            "{once}: {steps:?}\n{said}"
        );
    }
    let error = std::fs::read_to_string(dir.join("on_fail.txt")).unwrap_or_default();
    assert!(
        error.contains("first attempt ✗"),
        "on_fail is passed the last attempt's fault: {error:?}\n{said}"
    );
    assert!(
        dir.join("on_fail.done").exists(),
        "on_fail ran in full:\n{said}"
    );
    assert_on_stop_ran_in_full(dir, &said);
    assert!(
        !faulted_stopped(&said),
        "nothing faulted `stopped`:\n{said}"
    );
}

/// **A stop between the claim and the run.** The plugin's `poll` is held after the stop
/// is dispatched, and then hands over a unit it has claimed. afkd hands the unit straight
/// back with a `release` marked `handed_back`, so the plugin can keep its place: no
/// `on_claim` runs, no attempt starts, nothing is finished and nothing more is polled, and
/// `on_stop` runs in full.
#[test]
fn a_stop_while_the_poll_claims_hands_the_unit_back_marked() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        let hooks = format!(
            "  on_claim proc(card: kanban.Card) {{\n    _ = kanban.add_member(card)\n  }}\n{}",
            on_stop_hook(home)
        );
        drain_config(home, 1, "", &hooks, &stopper(home, "polling", "go.poll"))
    });
    let dir = home.path();
    std::fs::write(dir.join("hold.poll"), "").expect("touch hold.poll");
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = run_observing(dir, "on_stop.done");
    let said = narration(dir, &daemon.stderr);

    assert_eq!(daemon.status.code(), Some(0), "{said}");
    assert_eq!(
        stop_wait(dir, "go.poll").as_deref(),
        Some("false\n"),
        "the stop's wait timed out while the poll was held:\n{said}"
    );
    assert_eq!(
        every_step(dir),
        ["hello", "poll", "release kanban:1"],
        "the unit was handed back with nothing run on it and nothing polled after:\n{said}"
    );
    let requests = recorded(dir);
    assert_eq!(
        requests.last(),
        Some(&serde_json::json!({"call": "release", "key": "kanban:1", "handed_back": true})),
        "{said}"
    );
    assert!(!dir.join("ran.txt").exists(), "no attempt started:\n{said}");
    assert_on_stop_ran_in_full(dir, &said);
}

/// **Through the CLI verb.** A tracker-claimed run is in flight —
/// `on_claim` moved its card to `Pågående` — when the operator types `afk stop develop`.
/// The verb reports the drain in flight; the step then finishes, every statement after it
/// runs, and `on_done` still moves the card to review and comments its landing. No
/// second attempt or claim starts, and `on_stop` runs in
/// full before the service parks — on the stop's own edge, before any interrupt.
#[test]
fn afkd_stop_mid_step_lets_the_claimed_run_land_and_on_done_move_the_card() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        let hooks = format!(
            "  on_claim proc(card: kanban.Card) {{\n    _ = kanban.move_to(card, \"Pågående\", at=Top)\n  }}\n  on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {{\n    $ echo done #{{card.key}} ok=#{{bool.to_str(outcome.error == nil)}} > '{on_done}'\n    _ = kanban.move_to(card, \"Review — 着地\", at=Top)\n    _ = kanban.comment(card, \"landed ✓ — 着地 #{{card.key}}\")\n  }}\n{on_stop}",
            on_done = at(home, "on_done.txt"),
            on_stop = on_stop_hook(home),
        );
        drain_config(home, 2, &run_to_end_tail(home), &hooks, "")
    });
    let dir = home.path();
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = spawn_headless_streaming(dir, &[]);
    assert!(
        wait_for(&dir.join("started"), BUDGET),
        "the run never started"
    );
    let stop = run_subcommand_args_with_env(
        dir,
        &["stop", "develop"],
        &[("AFKD_CONTROL_SETTLE_MS", "1500")],
    );
    let (out, err) = (
        String::from_utf8_lossy(&stop.stdout),
        String::from_utf8_lossy(&stop.stderr),
    );
    assert_eq!(
        stop.status.code(),
        Some(0),
        "the stop was accepted:\n{out}{err}"
    );
    assert_eq!(out.trim_end(), "develop: draining a run in flight", "{err}");
    release_the_run(dir);
    let parked = {
        let deadline = std::time::Instant::now() + BUDGET;
        loop {
            let log = std::fs::read_to_string(daemon_log(dir)).unwrap_or_default();
            if log.contains("service develop: stopped") {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(BUDGET);
    let said = narration(dir, &out.stderr);

    assert!(parked, "the stop parked the service:\n{said}");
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
        "the run ran to its end after the stop:\n{said}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("on_done.txt"))
            .ok()
            .as_deref(),
        Some("done kanban:1 ok=true\n"),
        "on_done ran with the run's own success:\n{said}"
    );
    assert_one_attempt(dir, &said);
    assert_eq!(
        every_step(dir),
        [
            "hello",
            "poll",
            "call move_to kanban:1",
            "classify kanban:1 clean",
            "finish kanban:1 clean",
            "call move_to kanban:1",
            "call comment kanban:1",
        ],
        "on_done moved the card and nothing was polled or claimed after:\n{said}"
    );
    let lists: Vec<String> = recorded(dir)
        .iter()
        .filter(|r| r["action"] == "move_to")
        .map(|r| r["args"]["list"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(lists, ["Pågående", "Review — 着地"], "{said}");
    assert_on_stop_ran_in_full(dir, &said);
    assert!(
        !faulted_stopped(&said),
        "nothing faulted `stopped`:\n{said}"
    );
}

/// **The force-quit half.** A hook runs under a live stop that a drain does not
/// reach, so its foreground `sleep 30` holds the graceful drain; the second interrupt
/// still kills it, and the daemon exits 130 well inside the hook's nominal 30s.
#[test]
fn a_force_quit_still_kills_a_running_hook() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        format!(
            r#"import "afkd"

import "@acme/kanban"

develop :: service(kanban) {{
  board        "https://kanban.example/b/42/看板"
  every        100ms
  max_attempts 1

  on_run proc(run: afkd.Run, card: kanban.Card) {{
    $ echo ran #{{card.key}} >> '{ran}'
  }}
  on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {{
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

/// Whether [`exec`] has counted `n` polls within `budget`.
fn polls_reach(home: &Path, n: u32, budget: Duration) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        let polls = std::fs::read_to_string(home.join("polls")).unwrap_or_default();
        if polls.trim().parse::<u32>().is_ok_and(|polls| polls >= n) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A tracker's `every` is the gap between two checks for work, as `interval`'s is between
/// two runs. With nothing to hand out, `every 100ms` polls four times well inside the
/// budget; the control, the same block without the line, checks once at arming and then
/// waits the thirty-second default, so no second poll comes in the next two seconds.
#[test]
fn every_is_the_gap_between_two_checks_for_work() {
    let home = home_configured(&[], "kanban:1", |home| config(home, false));
    let dir = home.path();
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = spawn_headless_streaming(dir, &[]);
    let polled = polls_reach(dir, 4, BUDGET);
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(BUDGET);
    let said = narration(dir, &out.stderr);
    assert!(polled, "every 100ms never reached a fourth poll:\n{said}");
    assert_eq!(out.status.code(), Some(0), "a graceful quit:\n{said}");

    let config = config(dir, false);
    let bare = config.replace("  every        100ms\n", "");
    assert_ne!(
        bare, config,
        "the cadence line moved and the control no longer applies"
    );
    std::fs::write(daemon_afk(dir), bare).expect("rewrite the config");
    for counted in ["polls", "calls.jsonl"] {
        std::fs::remove_file(dir.join(counted)).expect("clear the first leg's count");
    }

    let daemon = spawn_headless_streaming(dir, &[]);
    let first = polls_reach(dir, 1, BUDGET);
    let second = polls_reach(dir, 2, Duration::from_secs(2));
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(BUDGET);
    let said = narration(dir, &out.stderr);
    assert!(first, "the tracker never checked at arming:\n{said}");
    assert!(
        !second,
        "a second poll came before the 30s default:\n{said}"
    );
    assert_eq!(out.status.code(), Some(0), "a graceful quit:\n{said}");
}

// ---- an abandon that cuts a wait for a lane or a lock ------------------------------------

/// `develop` as [`drain_config`] writes it, its `on_run` being `on_run` (the statements of a
/// body, indented four spaces), with the post-run `hooks`, then `extra` beside it.
fn lane_config(on_run: &str, hooks: &str, extra: &str) -> String {
    let config = format!(
        r#"
import "@acme/kanban"

develop :: service(kanban) {{
  board        "https://kanban.example/b/42/看板"
  every        100ms
  max_attempts 1

  on_run proc(run: afkd.Run, card: kanban.Card) {{
{on_run}  }}
{hooks}}}
{extra}"#
    );
    format!("{}{config}", std_imports(&config))
}

/// The `on_run` of a run that waits for the lane `heavy` once `held` says another service
/// holds it: it records the attempt, touches `started` and enters the lane, whose block
/// would write `never.txt`.
fn waits_on_the_lane(home: &Path) -> String {
    format!(
        "    $ while [ ! -e '{held}' ]; do sleep 0.05; done\n    $ echo ran #{{card.key}} >> '{ran}'\n    $ touch '{started}'\n    with queue(heavy) {{\n      $ echo never >> '{never}'\n    }}\n",
        held = at(home, "held"),
        ran = at(home, "ran.txt"),
        started = at(home, "started"),
        never = at(home, "never.txt"),
    )
}

/// The lane `heavy`, one place wide, and `holder`, which takes it, touches `held` and keeps
/// it until the test touches `go`.
fn holder(home: &Path) -> String {
    format!(
        r"
heavy :: queue {{ capacity 1 }}

holder :: service(interval) {{
  every 100ms

  on_run proc(run: afkd.Run) {{
    $ true
    with queue(heavy) {{
      $ touch '{held}'; while [ ! -e '{go}' ]; do sleep 0.05; done
    }}
    $ true
  }}
}}
",
        held = at(home, "held"),
        go = at(home, "go"),
    )
}

/// The `on_run` of a run that waits for the file lock `build.lock` under `home`, which the
/// test holds: it records the attempt, touches `started` and enters the lock, whose block
/// would write `never.txt`.
fn waits_on_the_lock(home: &Path) -> String {
    format!(
        "    $ echo ran #{{card.key}} >> '{ran}'\n    $ touch '{started}'\n    with fs.lock(\"{lock}\") {{\n      $ echo never >> '{never}'\n    }}\n",
        ran = at(home, "ran.txt"),
        started = at(home, "started"),
        lock = at(home, "build.lock"),
        never = at(home, "never.txt"),
    )
}

/// Polls until `cond` holds, up to `budget`; whether it did.
fn settles(budget: Duration, cond: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        if cond() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether `daemon.log` has said `needle` within `budget`.
fn logged(home: &Path, needle: &str, budget: Duration) -> bool {
    settles(budget, || {
        std::fs::read_to_string(daemon_log(home))
            .unwrap_or_default()
            .contains(needle)
    })
}

/// The rows `afk runs` lists for `develop`, newest first.
fn develop_runs(home: &Path) -> Vec<String> {
    let (out, _, _) = run(home, &["runs"]);
    out.lines()
        .filter(|line| line.split_whitespace().next() == Some("develop"))
        .map(str::to_owned)
        .collect()
}

/// `develop`'s line in `afk status`.
fn develop_status(home: &Path) -> String {
    let (out, _, _) = run(home, &["status"]);
    out.lines()
        .find(|line| line.split_whitespace().next() == Some("develop"))
        .unwrap_or_default()
        .to_owned()
}

/// Asserts what a run an abandon cut while it waited leaves: the claim given back plainly, with
/// no attempt marked failed and nothing finished, no `on_fail`, and one attempt recorded.
fn assert_given_back_not_given_up(home: &Path, said: &str) {
    assert_eq!(
        every_step(home),
        [
            "hello",
            "poll",
            "classify kanban:1 failed",
            "release kanban:1"
        ],
        "the claim went back and nothing was finished or marked failed:\n{said}"
    );
    assert_eq!(
        recorded(home).last(),
        Some(&serde_json::json!({"call": "release", "key": "kanban:1"})),
        "a plain release, not a handed-back one:\n{said}"
    );
    assert!(
        !home.join("on_fail.txt").exists() && !home.join("on_fail.done").exists(),
        "on_fail ran for a stopped run:\n{said}"
    );
    assert!(
        !home.join("never.txt").exists(),
        "the block ran with no place:\n{said}"
    );
    assert_one_attempt(home, said);
}

/// Asserts `afk runs` and `afk status` read `develop`'s run as stopped, not failed.
fn assert_reads_stopped(home: &Path) {
    let rows = develop_runs(home);
    assert_eq!(rows.len(), 1, "one run: {rows:?}");
    assert!(
        rows[0].ends_with("stopped"),
        "afk runs reads the run stopped: {rows:?}"
    );
    let status = develop_status(home);
    assert!(
        status.contains("last stopped"),
        "afk status reads its last run stopped: {status:?}"
    );
}

/// Whether `afk runs` lists a run of `develop` waiting on the lane `heavy`.
fn waits_on_heavy(home: &Path) -> bool {
    develop_runs(home)
        .iter()
        .any(|row| row.contains("waiting on") && row.contains("heavy"))
}

/// Runs `afk stop develop`, which only drains: the run is left to finish, so the stop reports
/// it draining, and for about a second after it the run is still waiting, its block not run
/// and the service not parked. `waiting` says whether the run still reads as waiting.
fn assert_a_stop_waits(home: &Path, waiting: impl Fn() -> bool) {
    let stop = run_subcommand_args_with_env(
        home,
        &["stop", "develop"],
        &[("AFKD_CONTROL_SETTLE_MS", "1500")],
    );
    let (out, err) = (
        String::from_utf8_lossy(&stop.stdout),
        String::from_utf8_lossy(&stop.stderr),
    );
    assert_eq!(
        stop.status.code(),
        Some(0),
        "the stop was accepted:\n{out}{err}"
    );
    assert_eq!(out.trim_end(), "develop: draining a run in flight", "{err}");
    assert!(
        !settles(Duration::from_secs(1), || !waiting()),
        "the drain cut the run's wait"
    );
    assert!(
        !home.join("never.txt").exists(),
        "the block ran with no place"
    );
    assert!(
        !logged(home, "service develop: stopped", Duration::ZERO),
        "the drain parked the service while the run still waited"
    );
}

/// Runs `afk stop --abandon develop` after the drain of [`assert_a_stop_waits`], which cuts
/// the run's wait: it reports the abandon and the service parks stopped once the run ends.
fn abandon_the_wait(home: &Path) {
    let (out, err, code) = run(home, &["stop", "--abandon", "develop"]);
    assert_eq!(code, Some(0), "the abandon was accepted:\n{out}{err}");
    assert_eq!(out.trim_end(), "develop: abandoned", "{err}");
    assert!(
        logged(home, "service develop: stopped", BUDGET),
        "the abandon never parked the service"
    );
}

/// **An abandon that cuts a wait on a queue.** `develop`'s run waits for the full lane
/// `heavy`. `afk stop develop` leaves the run to finish, so it goes on waiting for its place;
/// `afk stop --abandon develop` cuts the wait. The run ends stopped, not failed: no
/// `on_fail`, no attempt marked failed, nothing finished — the claim goes back to the plugin,
/// plainly, for the next poll of a running copy to claim again.
#[test]
fn an_abandon_that_cuts_a_wait_on_a_queue_gives_the_claim_back_not_up() {
    let home = home_configured_with_hello(&["kanban:1"], "kanban:1", HELLO_MARKS, |home| {
        lane_config(&waits_on_the_lane(home), &on_fail_hook(home), &holder(home))
    });
    let dir = home.path();
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = spawn_headless_streaming(dir, &[]);
    assert!(
        wait_for(&dir.join("started"), BUDGET),
        "the run never started"
    );
    assert!(
        settles(BUDGET, || waits_on_heavy(dir)),
        "the run never waited on the lane: {:?}",
        develop_runs(dir)
    );
    assert_a_stop_waits(dir, || waits_on_heavy(dir));
    abandon_the_wait(dir);
    assert_reads_stopped(dir);

    release_the_run(dir);
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(BUDGET);
    let said = narration(dir, &out.stderr);
    assert_eq!(out.status.code(), Some(0), "graceful quit:\n{said}");
    assert_given_back_not_given_up(dir, &said);
}

/// **An abandon that cuts a wait on a lock.** The test holds the `flock` on `build.lock`, so
/// `develop`'s run waits for it; a plain stop leaves the run waiting and the abandon ends it
/// stopped, as for a queue.
#[test]
fn an_abandon_that_cuts_a_wait_on_a_lock_gives_the_claim_back_not_up() {
    let home = home_configured_with_hello(&["kanban:1"], "kanban:1", HELLO_MARKS, |home| {
        lane_config(&waits_on_the_lock(home), &on_fail_hook(home), "")
    });
    let dir = home.path();
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    // The lock is the open file's, held by this process until `theirs` drops.
    let theirs = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("build.lock"))
        .expect("open the lock file");
    let locked = {
        use std::os::fd::AsRawFd as _;
        // SAFETY: `theirs` is an open file for the whole call.
        unsafe { libc::flock(theirs.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }
    };
    assert_eq!(locked, 0, "the test takes the lock first");

    let daemon = spawn_headless_streaming(dir, &[]);
    assert!(
        wait_for(&dir.join("started"), BUDGET),
        "the run never started"
    );
    // The run only polls the lock, so while it waits the block has not run and the log has
    // not said the service parked; both are asserted inside.
    assert_a_stop_waits(dir, || !dir.join("never.txt").exists());
    abandon_the_wait(dir);
    assert_reads_stopped(dir);

    daemon.signal(libc::SIGINT);
    let out = daemon.reap(BUDGET);
    drop(theirs);
    let said = narration(dir, &out.stderr);
    assert_eq!(out.status.code(), Some(0), "graceful quit:\n{said}");
    assert_given_back_not_given_up(dir, &said);
}

/// **A stop that drains a run inside its queue.** The lane is free, so the run holds it when
/// the stop lands: the run drains as ever, fails after the block and gives the issue up
/// through `on_fail`, with nothing released.
#[test]
fn a_stop_that_drains_a_run_inside_its_queue_still_fails_it() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        let on_run = format!(
            "    with queue(heavy) {{\n      {block}\n    }}\n    fail(\"inside the lane ✗\")\n",
            block = blocked_until_go(home),
        );
        lane_config(
            &on_run,
            &on_fail_hook(home),
            "\nheavy :: queue { capacity 1 }\n",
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
    let stop = run_subcommand_args_with_env(
        dir,
        &["stop", "develop"],
        &[("AFKD_CONTROL_SETTLE_MS", "1500")],
    );
    let (out, err) = (
        String::from_utf8_lossy(&stop.stdout),
        String::from_utf8_lossy(&stop.stderr),
    );
    assert_eq!(out.trim_end(), "develop: draining a run in flight", "{err}");
    release_the_run(dir);
    assert!(
        logged(dir, "service develop: stopped", BUDGET),
        "the stop never parked the service"
    );
    assert!(
        wait_for(&dir.join("on_fail.done"), BUDGET),
        "on_fail never ran"
    );
    let rows = develop_runs(dir);
    assert!(
        rows.len() == 1 && rows[0].ends_with("failed"),
        "afk runs reads the run failed: {rows:?}"
    );
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(BUDGET);
    let said = narration(dir, &out.stderr);

    assert_eq!(out.status.code(), Some(0), "graceful quit:\n{said}");
    assert_one_attempt(dir, &said);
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
        "the claim was finished failed and never released:\n{said}"
    );
    let error = std::fs::read_to_string(dir.join("on_fail.txt")).unwrap_or_default();
    assert!(
        error.contains("inside the lane ✗"),
        "on_fail is passed the block's own fault: {error:?}\n{said}"
    );
}
