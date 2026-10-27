//! End-to-end plugin withables (lang-v2 §15.2): the real `afkd` binary on a v2 config where
//! a service of a proto 2 plugin's own trigger kind opens the plugin's `lock` around its
//! `on_run`'s action, and an interval service opens its `hold` around one of its own.
//!
//! The plugin, `@test/kanban`, is a shell script that records every request it is sent
//! beside the pid of the child that received it. So the record shows each scope entered
//! and left once, on which child, and in what order against the block's action: the
//! `lock` over the trigger child that was greeted and polled, between its `poll` and its
//! `finish`, and the `hold` over a child started for the scope alone, which the block's
//! action, on a child of its own, falls inside. The `lock`'s requests are compared to the
//! guide's documented `scope-transcript` as JSON, and the unit the plugin hands over is
//! lifted from it, so the page and the wire cannot disagree.

use std::path::Path;
use std::time::{Duration, Instant};

use common::*;
use serde_json::Value;

mod common;

/// The plugin authoring guide, whose `scope-transcript` this test checks against the wire.
const PLUGINS_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/plugins.md"
));

/// `@test/kanban`'s proto 2 manifest: the handle type `Card`, a claiming main trigger kind
/// `card` whose `on_run` is passed one, the action `note` taking a string and a named-only
/// `list[string]`, and two withables: `lock`, taking a `Card` as the guide's manifest
/// declares it, and `hold`, taking a string.
const MANIFEST: &str = r#"name = "@test/kanban"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-kanban"
exec = "afkd-kanban"

[[handle]]
name = "Card"
field = [ { name = "title", type = "string" } ]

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

[[action]]
name = "note"

  [[action.param]]
  name = "text"
  type = "string"
  required = true

  [[action.param]]
  name = "labels"
  type = "list[string]"
  named_only = true
  default = []

[[withable]]
name = "lock"

  [[withable.param]]
  name = "card"
  type = "Card"
  required = true

[[withable]]
name = "hold"

  [[withable.param]]
  name = "name"
  type = "string"
  required = true
"#;

/// The `hold` the digest opens: wide glyphs and spaces.
const HOLD: &str = "digest — 夜間 ✓";

/// The guide's `scope-transcript` requests, decoded: the `→` lines, in order.
fn documented_requests() -> Vec<Value> {
    doc_example(PLUGINS_MD, "scope-transcript")
        .lines()
        .filter_map(|line| line.trim().strip_prefix('→'))
        .map(|line| serde_json::from_str(line.trim()).expect("a documented request is JSON"))
        .collect()
}

/// The unit the plugin hands over: the card the documented `enter` names.
fn documented_unit() -> Value {
    let card = &documented_requests()[0]["args"]["card"];
    serde_json::json!({"fire": true, "unit": {"id": card["id"], "key": card["key"]}})
}

/// The plugin's executable. Every request is logged to `calls.jsonl` as
/// `{"pid":…,"request":…}`, before it is answered. The first `poll` hands over the
/// [`documented_unit`] and every later one is idle; a `call` touches `<label>.marker` for
/// its first label, then is ok; `hello` greets in proto 2, and everything else, `enter`,
/// `exit` and `finish` among it, is ok.
fn exec(home: &Path) -> String {
    format!(
        r#"#!/bin/sh
dir='{dir}'
reply() {{ printf '%s\n' "$1"; }}
while IFS= read -r request; do
  printf '{{"pid":%s,"request":%s}}\n' "$$" "$request" >> "$dir/calls.jsonl"
  call=$(printf '%s\n' "$request" | sed -n 's/^{{"call":"\([a-z_]*\)".*/\1/p')
  case "$call" in
    poll)
      if [ -e "$dir/polled" ]; then reply '{{"fire":false}}'; else : > "$dir/polled"; reply '{unit}'; fi ;;
    call)
      label=$(printf '%s\n' "$request" | sed -n 's/.*"labels":\["\([a-z_]*\)".*/\1/p')
      : > "$dir/$label.marker"
      reply '{{"ok":true}}' ;;
    hello) reply '{{"ok":true,"proto":2}}' ;;
    *) reply '{{"ok":true}}' ;;
  esac
done
"#,
        dir = home.display(),
        unit = documented_unit(),
    )
}

/// The v2 config: `develop`, a service of the plugin's own kind, opens `lock` over the card
/// it is handed around a `note`; `digest`, an interval service, opens `hold` around a
/// `note` of its own, once, behind a sentinel.
fn config(home: &Path) -> String {
    format!(
        r#"import "core"; import "core:fs"; import "core:interval"

import "@test/kanban"

develop :: service(kanban) {{
  board         "https://kanban.example/b/42/看板"
  poll_interval 100ms
  max_attempts  1

  on_run proc(run: core.Run, card: kanban.Card) {{
    with kanban.lock(card) {{
      kanban.note("inside the lock — 鍵 ✓", labels=["in_lock"])
    }}
  }}
}}

digest :: service(interval) {{
  every 200ms

  on_run proc(run: core.Run) {{
    if fs.is_file("{sentinel}") {{ return }}
    $ touch '{sentinel}'
    with kanban.hold("{HOLD}") {{
      kanban.note("inside the hold", labels=["in_hold"])
    }}
  }}
}}
"#,
        sentinel = home.join("digest.sentinel").display(),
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

/// A home holding `@test/kanban` running [`exec`] and the [`config`].
fn home() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::TempDir::new().expect("tempdir");
    std::fs::create_dir_all(config_dir(home.path())).expect("mk the config dir");
    std::fs::write(daemon_afkd(home.path()), config(home.path())).expect("write config");
    let plugin = plugins_root(home.path()).join("@test").join("kanban");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), MANIFEST).expect("write the manifest");
    let exec_path = plugin.join("afkd-kanban");
    std::fs::write(&exec_path, exec(home.path())).expect("write the plugin");
    std::fs::set_permissions(&exec_path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    home
}

/// Every request the plugin logged, decoded, in order.
fn recorded(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("calls.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("each logged request is one JSON line"))
        .collect()
}

/// The `call` name of a logged request.
fn call_of(line: &Value) -> &str {
    line["request"]["call"].as_str().unwrap_or_default()
}

#[test]
fn a_services_on_run_enters_and_leaves_each_plugin_scope_once() {
    let home = home();
    let dir = home.path();
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = spawn_headless(dir, &[]);
    let markers = ["in_lock", "in_hold"].map(|label| dir.join(format!("{label}.marker")));
    let exits = || {
        recorded(dir)
            .iter()
            .filter(|l| call_of(l) == "exit")
            .count()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while !(markers.iter().all(|m| m.exists()) && exits() >= 2) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(10));
    let said = String::from_utf8_lossy(&out.stderr);
    let logged = recorded(dir);
    assert!(
        markers.iter().all(|m| m.exists()) && exits() == 2,
        "not every scope reached the plugin; stderr=\n{said}\nlogged={logged:#?}"
    );
    let requests_of = |pid: &Value| -> Vec<&Value> {
        logged
            .iter()
            .filter(|l| &l["pid"] == pid)
            .map(|l| &l["request"])
            .collect()
    };
    let names = |requests: &[&Value]| -> Vec<String> {
        requests
            .iter()
            .map(|r| r["call"].as_str().unwrap_or_default().to_string())
            .collect()
    };

    // The trigger route: `develop`'s `lock` over the child that was greeted and polled,
    // entered once and left once around the block's `call`, all before the run's `finish`.
    let greeted = &logged
        .iter()
        .find(|l| call_of(l) == "hello")
        .expect("the trigger child was greeted")["pid"];
    let trigger = requests_of(greeted);
    let trigger_names = names(&trigger);
    let scoped: Vec<&str> = trigger_names
        .iter()
        .map(String::as_str)
        .filter(|name| ["enter", "call", "exit"].contains(name))
        .collect();
    assert_eq!(scoped, ["enter", "call", "exit"], "{trigger_names:?}");
    let at = |name: &str| trigger_names.iter().position(|n| n == name);
    assert!(
        at("poll") < at("enter") && at("exit") < at("finish"),
        "the scope sits inside the run: {trigger_names:?}"
    );
    let scope_requests: Vec<Value> = trigger
        .iter()
        .filter(|r| r["call"] == "enter" || r["call"] == "exit")
        .map(|r| (*r).clone())
        .collect();
    assert_eq!(
        scope_requests,
        documented_requests(),
        "the guide's scope-transcript is what afkd sends"
    );
    let inside = trigger
        .iter()
        .find(|r| r["call"] == "call")
        .expect("logged above");
    assert_eq!(inside["args"]["labels"], serde_json::json!(["in_lock"]));

    // The per-call route: `digest`'s `hold` over one child started for the scope, asked
    // exactly `enter` then `exit` and nothing else, no `hello`; the block's `note`, on a
    // child of its own, falls between the two in the log.
    let hold = serde_json::json!({"name": HOLD});
    let scope_pids: Vec<&Value> = logged
        .iter()
        .filter(|l| call_of(l) == "enter" && l["request"]["withable"] == "hold")
        .map(|l| &l["pid"])
        .collect();
    assert_eq!(scope_pids.len(), 1, "one `hold` scope: {logged:#?}");
    let scope_pid = scope_pids[0];
    assert_ne!(scope_pid, greeted, "not the trigger child");
    assert_eq!(
        requests_of(scope_pid),
        [
            // `@test/kanban` declares no `[config]`, so its settings are `{}`.
            &serde_json::json!({"call": "enter", "proto": 2, "withable": "hold", "args": hold, "settings": {}}),
            &serde_json::json!({"call": "exit", "withable": "hold", "args": hold}),
        ],
        "the scope's child received its two requests and nothing else"
    );
    let position = |pred: &dyn Fn(&Value) -> bool| {
        logged
            .iter()
            .position(pred)
            .expect("the request was logged")
    };
    let entered = position(&|l| &l["pid"] == scope_pid && call_of(l) == "enter");
    let left = position(&|l| &l["pid"] == scope_pid && call_of(l) == "exit");
    let noted = position(&|l| {
        call_of(l) == "call" && l["request"]["args"]["labels"] == serde_json::json!(["in_hold"])
    });
    assert!(
        entered < noted && noted < left,
        "the block's action runs inside the scope: {logged:#?}"
    );
    assert_ne!(
        &logged[noted]["pid"], scope_pid,
        "the block's action gets a child of its own"
    );
}
