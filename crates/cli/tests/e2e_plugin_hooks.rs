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
//! Every unit also carries its `Card`'s declared fields: a second test reads them in every
//! slot, and reads one the plugin left out.
//!
//! A third test passes a handle of the wrong type, which `validate` refuses at load, and a
//! gated fourth runs a hook under the service's `env` and `sandbox`, where bwrap and
//! unprivileged user namespaces are usable.
//!
//! The rest stop the daemon or the service while a run is in flight. A graceful quit —
//! SIGINT, or `daemon.quit()` from another service — and a service stop — `afkd stop`, or
//! `daemon.stop` from another service — both drain: the run and its post-run hook finish,
//! no further attempt or poll starts, and a stop's `on_stop` runs in full. Only an abandon
//! (`e2e_control.rs`) cuts a run, and only a second interrupt cuts a hook.

mod common;

use std::path::Path;
use std::time::Duration;

use common::*;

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

  # The shape a tracker release installed today still declares, its run read as
  # never written: a config's `on_claim` is passed the pull request alone.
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
  default = "afkd-bot ✓"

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
"#;

/// The plugin's `hello` reply: proto 2 and the two optional calls it answers. Its `values`
/// is what a plugin written before values went still sends, ignored like any unknown key:
/// the reply arms all the same.
const HELLO: &str =
    r#"{"ok":true,"proto":2,"calls":["release","classify"],"values":{"me":"afkd-bot ✓"}}"#;

/// [`HELLO`], also asking for the per-attempt `attempt_failed` mark — which [`exec`] holds
/// until the test touches `go2`, so a test can land a stop between two attempts.
const HELLO_MARKS: &str = r#"{"ok":true,"proto":2,"calls":["release","classify","attempt_failed"],"values":{"me":"afkd-bot ✓"}}"#;

/// The v2 config: `develop` fills all four hooks, or the three post-run ones when
/// `on_claim` is false, each naming the parameters its kind passes (lang-v2 §12.6) and
/// passing the card it is handed to each action. `on_run` records the unit it ran for,
/// from the unit's environment and from the item it is passed, into `ran.txt` and fails
/// for a unit whose environment says so. Each post-run hook's comment names the item's key
/// and the outcome it is passed. Each action's error is checked and fails its hook, naming
/// the action, since no call fails the run by itself (§7.9).
fn config(home: &Path, on_claim: bool) -> String {
    let claim = if on_claim {
        "  on_claim(card: kanban.Card) {\n    added := kanban.add_member(card)\n    if added != nil { fail(\"@acme/kanban.add_member: #{added.message}\") }\n    moved := kanban.move_to(card, \"In Progress — 進行中 ✓\", at=.top)\n    if moved != nil { fail(\"@acme/kanban.move_to: #{moved.message}\") }\n  }\n"
    } else {
        ""
    };
    format!(
        r#"import "core"

import "@acme/kanban"

develop :: service(kanban) {{
  board         "https://kanban.example/b/42/看板"
  poll_interval 100ms
  max_attempts  1

{claim}  on_run(run: core.Run, card: kanban.Card) {{
    $ echo ran $KANBAN_KEY #{{card.id}} >> '{ran}'
    $ test "$KANBAN_FATE" != fail
  }}
  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) {{
    err := kanban.comment(card, "landed ✓ — 着地 #{{card.key}} ok=#{{outcome.ok}}")
    if err != nil {{ fail("@acme/kanban.comment: #{{err.message}}") }}
  }}
  on_fail(_: core.Run, card: kanban.Card, outcome: core.Outcome) {{
    err := kanban.comment(card, "failed — 失敗 #{{card.key}} ok=#{{outcome.ok}}: #{{outcome.error}}")
    if err != nil {{ fail("@acme/kanban.comment: #{{err.message}}") }}
  }}
  on_park(run: core.Run, card: kanban.Card, outcome: core.Outcome) {{
    err := kanban.comment(card, "parked ✓ #{{card.key}} ok=#{{outcome.ok}} error=#{{outcome.error}}")
    if err != nil {{ fail("@acme/kanban.comment: #{{err.message}}") }}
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
/// answered once the test touches `go2`.
fn exec(home: &Path, units: &[&str], last: &str, hello: &str) -> String {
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
            "unit": {"id": id, "key": key, "env": env, "fields": fields(key)},
        });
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
    hello) reply '{hello}' ;;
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
    std::fs::write(daemon_afkd(home.path()), config(home.path())).expect("write config");
    let plugin = plugins_root(home.path()).join("@acme").join("kanban");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), MANIFEST).expect("write the manifest");
    let exec_path = plugin.join("afkd-kanban");
    std::fs::write(&exec_path, exec(home.path(), units, last, hello)).expect("write the plugin");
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

/// Every slot of `develop` reads the `Card`'s declared fields the plugin sent with the
/// claim (lang-v2 §5.9): each appends its name, the card's key and title to `fields.txt` —
/// `on_run` its url too — and each post-run hook's comment carries the title. `kanban:5`
/// comes without its title, so its `on_claim` fails naming the field the plugin left out.
#[test]
fn a_claimed_cards_fields_reach_every_slot_and_an_unsent_one_is_named() {
    let units = ["kanban:5", "kanban:2", "kanban:3", "kanban:4"];
    let home = home_configured(&units, "kanban:4", |home| {
        let log = at(home, "fields.txt");
        let post = |slot: &str, word: &str| {
            format!(
                "  {slot}(_: core.Run, card: kanban.Card, _: core.Outcome) {{\n    \
                 $ echo {word} #{{card.key}} #{{card.title}} >> '{log}'\n    \
                 kanban.comment(card, \"{word} #{{card.title}}\")\n  }}\n"
            )
        };
        format!(
            r#"import "core"

import "@acme/kanban"

develop :: service(kanban) {{
  board         "https://kanban.example/b/42/看板"
  poll_interval 100ms
  max_attempts  1

  on_claim(card: kanban.Card) {{
    $ echo claim #{{card.key}} #{{card.title}} >> '{log}'
  }}
  on_run(run: core.Run, card: kanban.Card) {{
    $ echo run #{{card.key}} #{{card.title}} #{{card.url}} >> '{log}'
    $ test "$KANBAN_FATE" != fail
  }}
{done}{fail}{park}}}
"#,
            done = post("on_done", "done"),
            fail = post("on_fail", "fail"),
            park = post("on_park", "park"),
        )
    });
    let dir = home.path();

    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = run_observing(dir, "done.marker");
    let said = narration(dir, &daemon.stderr);
    assert_eq!(daemon.status.code(), Some(0), "{said}");

    // Each slot read what the plugin sent, the same in every slot, with the title's
    // `$(id)` written out rather than run; kanban:5 reached no slot's first line.
    let expected: String = [
        ("claim", "kanban:2", false),
        ("run", "kanban:2", true),
        ("done", "kanban:2", false),
        ("claim", "kanban:3", false),
        ("run", "kanban:3", true),
        ("fail", "kanban:3", false),
        ("claim", "kanban:4", false),
        ("run", "kanban:4", true),
        ("park", "kanban:4", false),
    ]
    .iter()
    .map(|(slot, key, url)| {
        let url = match url {
            true => format!(" {}", fields(key)["url"].as_str().unwrap_or_default()),
            false => String::new(),
        };
        format!("{slot} {key} {}{url}\n", title(key))
    })
    .collect();
    assert_eq!(
        std::fs::read_to_string(dir.join("fields.txt")).unwrap_or_default(),
        expected,
        "{said}"
    );

    // The unsent field fails kanban:5's `on_claim` by name, not as a missing key, and the
    // claim is given back with no run.
    assert!(
        said.contains("on_claim failed for kanban:5: ")
            && said.contains("daemon.afkd:")
            && said.contains("@acme/kanban sent no title for this card"),
        "the unsent title is named:\n{said}"
    );
    assert!(!said.contains("no key"), "{said}");
    let requests = recorded(dir);
    let steps = worked(&requests);
    assert_eq!(
        steps[..3],
        ["hello", "poll", "release kanban:5"],
        "{requests:#?}"
    );
    assert!(
        !steps
            .iter()
            .any(|s| s.contains("kanban:5") && s != "release kanban:5"),
        "{requests:#?}"
    );

    // The comments carry the titles, and each names its card by its id and key alone: the
    // fields stay on afkd's side of an action's handle argument.
    let comments: Vec<(serde_json::Value, String)> = requests
        .iter()
        .filter(|r| r["call"] == "call")
        .map(|r| {
            let text = r["args"]["text"].as_str().unwrap_or_default().to_string();
            (r["args"]["card"].clone(), text)
        })
        .collect();
    let comment = |word: &str, key: &str| {
        let id = key.trim_start_matches("kanban:");
        (
            serde_json::json!({"id": id, "key": key}),
            format!("{word} {}", title(key)),
        )
    };
    assert_eq!(
        comments,
        [
            comment("done", "kanban:2"),
            comment("fail", "kanban:3"),
            comment("park", "kanban:4"),
        ]
    );
}

/// A handle of another type than the action's is refused at load (lang-v2 §5.9, §16.3):
/// `reviews` hands its `on_claim`'s `kanban.Pull_Request` to `move_to`, which takes the
/// `kanban.Card` it acts on. `validate` says so, at the argument, and the daemon never runs.
#[test]
fn passing_a_handle_of_the_wrong_type_is_a_load_error() {
    let home = home_configured(&["kanban:1"], "kanban:1", |_| {
        r#"import "core"

import "@acme/kanban"

reviews :: service(kanban.pr) {
  poll_interval 100ms

  on_claim(pr: kanban.Pull_Request) {
    _ = kanban.move_to(pr, "Review — 査読")
  }
  on_run(run: core.Run, pr: kanban.Pull_Request) {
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
        "daemon.afkd:9:24: error: expected kanban.Card, found kanban.Pull_Request\n    \
         _ = kanban.move_to(pr, \"Review — 査読\")\n                       ^^\n  \
         note: parameter card of kanban.move_to takes a kanban.Card\n  \
         note: \"pr\" is a kanban.Pull_Request, declared here (daemon.afkd:8)\n",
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
            r##"import "core"; import "core:env"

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

  on_run(run: core.Run, card: kanban.Card) {{
    $ printf '%s\n' "$HOOK_TAG" > #{{run.scratch_dir}}/run.txt
    with sandbox(quiet) {{
      $ printf '%s\n' "$HOOK_TAG" > "$AFKD_SCRATCH_DIR/with.txt"
    }}
  }}
  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) {{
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
/// then running `tail`, plus the post-run `hooks`; then `extra` services beside it, with
/// the std imports all of it uses.
fn drain_config(home: &Path, max_attempts: u32, tail: &str, hooks: &str, extra: &str) -> String {
    let config = format!(
        r#"

import "@acme/kanban"

develop :: service(kanban) {{
  board         "https://kanban.example/b/42/看板"
  poll_interval 100ms
  max_attempts  {max_attempts}

  on_run(run: core.Run, card: kanban.Card) {{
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
        "  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) {{\n    $ echo done #{{card.key}} ok=#{{outcome.ok}} > '{on_done}'\n    kanban.comment(card, \"landed ✓ — 着地 #{{card.key}}\")\n  }}\n",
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
        "  on_fail(_: core.Run, card: kanban.Card, outcome: core.Outcome) {{\n    $ echo #{{outcome.error}} > '{on_fail}'\n    kanban.move_to(card, \"Backlog\", at=.bottom)\n    kanban.comment(card, \"failed — 失敗 #{{card.key}}\")\n    $ touch '{done}'\n  }}\n",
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
            r#"quitter :: service(interval) {{
  every 100ms

  on_run(run: core.Run) {{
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
        "  on_stop() {{\n    $ echo 'parked — 停止 ✓' > '{on_stop}'\n    note := \"on_stop ran to its end\"\n    if len(note) > 0 {{\n      $ touch '{done}'\n    }}\n  }}\n",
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

  on_run(run: core.Run) {{
    if fs.is_file("{key}") && !fs.is_file("{sent}") {{
      $ touch '{sent}'
      r := daemon.stop(develop, wait=true, timeout=1s)
      $ echo #{{r == nil}} > '{release}'
    }}
  }}
}}
"#,
        key = at(home, key),
        sent = at(home, "stop_sent"),
        release = at(home, release),
    )
}

/// Assert `on_stop` ran every statement: its file is whole and its last line touched the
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

/// `stopper` stops `develop` while its run is blocked — a `daemon.stop(other)`, through
/// the supervisor seam `afkd stop` and the dashboard's `x` share — and the stop drains
/// like a quit: every statement after the wait still runs, `on_done` runs once with the
/// run's own success, no second attempt, poll or claim starts though the unit had a
/// second attempt to spend, and `on_stop` runs in full.
#[test]
fn a_service_stop_lets_the_run_in_flight_its_on_done_and_on_stop_finish() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        let hooks = format!("{}{}", on_done_hook(home), on_stop_hook(home));
        let stopper = stopper(home, "started", "go");
        drain_config(home, 2, &run_to_end_tail(home), &hooks, &stopper)
    });
    let dir = home.path();
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = run_observing(dir, "on_stop.done");
    let said = narration(dir, &daemon.stderr);

    assert_eq!(daemon.status.code(), Some(0), "{said}");
    assert_eq!(
        stop_wait(dir, "go").as_deref(),
        Some("false\n"),
        "the stop's wait timed out while the run was blocked:\n{said}"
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
            "classify kanban:1 clean",
            "finish kanban:1 clean",
            "call comment kanban:1",
        ],
        "on_done's action reached the plugin and nothing was polled after:\n{said}"
    );
    assert_on_stop_ran_in_full(dir, &said);
    assert!(
        !faulted_stopped(&said),
        "nothing faulted `stopped`:\n{said}"
    );
}

/// The stop lands while the run is blocked and the run then fails on its own: the fault
/// `on_fail` is passed is the run's, not a cut, `on_fail` runs once and in full, no retry
/// starts though two attempts are left, and `on_stop` still runs in full.
#[test]
fn a_service_stop_then_a_fault_runs_on_fail_once_with_no_retry() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        let hooks = format!("{}{}", on_fail_hook(home), on_stop_hook(home));
        let stopper = stopper(home, "started", "go");
        drain_config(home, 3, "    fail(\"cut short ✗\")\n", &hooks, &stopper)
    });
    let dir = home.path();
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = run_observing(dir, "on_stop.done");
    let said = narration(dir, &daemon.stderr);

    assert_eq!(daemon.status.code(), Some(0), "{said}");
    assert_eq!(
        stop_wait(dir, "go").as_deref(),
        Some("false\n"),
        "the stop's wait timed out while the run was blocked:\n{said}"
    );
    assert_one_attempt(dir, &said);
    let error = std::fs::read_to_string(dir.join("on_fail.txt")).unwrap_or_default();
    assert!(
        error.contains("cut short ✗"),
        "on_fail is passed the run's own fault: {error:?}\n{said}"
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
        "one failed finish, then on_fail's actions, and nothing after:\n{said}"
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

/// The first attempt fails at once and the drive is held in the plugin's
/// `attempt_failed` mark, between that attempt and the second; the stop lands there. The
/// second attempt never starts, the first decides the outcome, and `on_fail` runs once
/// with its fault — then `on_stop` runs in full.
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

/// A tracker-claimed run is in flight — `on_claim` moved its card to `Pågående` — when the operator
/// types `afkd stop develop`. The verb reports the drain in flight; the step then finishes, every
/// statement after it runs, and `on_done` still moves the card to review and comments its landing.
/// No second attempt or claim starts, and `on_stop` runs in full before the service parks — on the
/// stop's own edge, before any interrupt.
#[test]
fn afkd_stop_mid_step_lets_the_claimed_run_land_and_on_done_move_the_card() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        let hooks = format!(
            "  on_claim(card: kanban.Card) {{\n    kanban.move_to(card, \"Pågående\", at=.top)\n  }}\n  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) {{\n    $ echo done #{{card.key}} ok=#{{outcome.ok}} > '{on_done}'\n    kanban.move_to(card, \"Review — 着地\", at=.top)\n    kanban.comment(card, \"landed ✓ — 着地 #{{card.key}}\")\n  }}\n{on_stop}",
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
        .map(|r| r["args"]["list"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(lists, ["Pågående", "Review — 着地"], "{said}");
    assert_on_stop_ran_in_full(dir, &said);
    assert!(
        !faulted_stopped(&said),
        "nothing faulted `stopped`:\n{said}"
    );
}

/// A hook runs under a live stop that a drain does not reach, so its foreground
/// `sleep 30` holds the graceful drain; the second interrupt still kills it, and the
/// daemon exits 130 well inside the hook's nominal 30s.
#[test]
fn a_force_quit_still_kills_a_running_hook() {
    let home = home_configured(&["kanban:1"], "kanban:1", |home| {
        format!(
            r#"import "core"

import "@acme/kanban"

develop :: service(kanban) {{
  board         "https://kanban.example/b/42/看板"
  poll_interval 100ms
  max_attempts  1

  on_run(run: core.Run, card: kanban.Card) {{
    $ echo ran #{{card.key}} >> '{ran}'
  }}
  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) {{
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
