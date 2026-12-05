//! End-to-end plugin actions from any slot (reference §13.5): the real `afkd` binary on a v2
//! config where an interval service calls a proto 2 plugin's action from its `on_run` and
//! from a proc, and a service of that plugin's own trigger kind calls it from its `on_run`.
//!
//! The plugin, `@test/kanban`, is a shell script that records every request it is sent
//! beside the pid of the child that received it, the directory it ran in and an env value
//! it saw. So the record shows which calls went to a child started for that one call —
//! a pid that received nothing else, no `hello` — and which went to the trigger child,
//! whose pid also received `hello` and `poll`, and that a per-call child ran in the calling
//! service's `work_dir` with its `env`. No call passes `note`'s `by`, so each shows its
//! manifest default crossing either wire: how a plugin gives "myself" now that it exposes
//! no values.
//!
//! The plugin declares a `[config]`, and its settings file `plugins/@test/kanban.afk` sets
//! it (reference §13.9): each per-call child is sent the file's settings, typed, in its
//! request, and the trigger child none, its `hello` carrying its service's own.
//!
//! A second plugin, `@test/chat`, has an action that returns what it made: `send` answers
//! with the `Message` it sent, which the config edits and deletes. Over a per-call child the
//! reply's fields are read back into the next call, and a refusal is the result's `Err`;
//! over the trigger child the message it sent and the one it was handed are deleted alike.
//!
//! A third, `@test/tracker`, lists its issues: `issues` answers with a list of `Issue`
//! handles, and the config hands each to an action that takes a second `Issue`, by position
//! or by name, so the record shows both crossing as `{"id","key"}`.
//!
//! A fourth, `@test/vault`, declares a struct whose `token` is `secret` (lang-v2 §22.109):
//! its action echoes what it was sent to stderr and refuses with the token in its reason,
//! and the config stores a second token into the field by assignment, so every place afkd
//! prints a value, the console, the daemon log, the run log, the trace and `afk runs`,
//! `trace` and `top`, is checked to show `***` and neither token.
//!
//! A fifth, `@test/desk`, declares a handle whose `estimate` is an `int?` and whose `due` is
//! a `time`: its `fetch` answers with `"estimate": null` and a due time in unix
//! milliseconds, which the config reads as `nil` and as a `time.Time` it prints and compares
//! with `time.now()`, and its `touch` takes a named-only `int?`, left out in one call and
//! passed `nil` in the other.
//!
//! A sixth, `@test/meter`, has actions that return values of types its manifest writes: a
//! `list[str]` of urls, an `int?` it answers `null`, a `time` in unix milliseconds, and an
//! `int` it answers with a string, which the config reads as the list, `nil`, a time and the
//! call's `Err`.
//!
//! A seventh, `@test/bot`, nests its structs: a handle's `message` holds a `Chat` and the
//! `Message?` it replies to, a keyboard is a `list[list[Button]]`, and a `Workspace` holds an
//! `Account` whose `token` is secret. Its two units, with and without a reply, are read down
//! their fields, a message whose `chat.id` is a string is the call's `Err` naming the path,
//! and the nested token is `***` wherever afkd prints it.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::common::*;

/// `@test/kanban`'s proto 2 manifest: the handle type `Card`, a claiming main trigger kind
/// `card` whose `on_run` is passed one, one action, `note`, taking a string, a positional
/// string `by` defaulted to [`BY_DEFAULT`], and a named-only `list[str]` defaulted to
/// empty, and a `[config]` for its own settings file: a required `token`, a list of
/// `boards`, and a `refresh` and `retries` that default.
const MANIFEST: &str = r#"name = "@test/kanban"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-kanban"
exec = "afkd-kanban"

[[handle]]
name = "Card"
field = [ { name = "title", type = "str" } ]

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

[[action]]
name = "note"

  [[action.param]]
  name = "text"
  type = "str"
  required = true

  [[action.param]]
  name = "by"
  type = "str"
  default = "afkd-bot — 自分 ✓"

  [[action.param]]
  name = "labels"
  type = "list[str]"
  named_only = true
  default = []

[config]

[[config.setting]]
name = "token"
type = "str"
required = true

[[config.setting]]
name = "boards"
type = "list[str]"

[[config.setting]]
name = "refresh"
type = "duration"
default = "30s"

[[config.setting]]
name = "retries"
type = "int"
default = 3
"#;

/// The token the settings file starts with: quotes, wide glyphs and spaces, which the
/// request carries as JSON.
const TOKEN: &str = "tok-1 — トークン \"q\" ✓";

/// `plugins/@test/kanban.afk` with `token` and `refresh` as given, under a comment, with
/// two boards, one of them wide glyphs. `retries` is left to its default.
fn settings_file(token: &str, refresh: &str) -> String {
    let token = token.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "// ~/.config/afkd/plugins/@test/kanban.afk — 看板\n\
         token   \"{token}\"\n\
         boards  [\"看板 one\", \"two words\"]\n\
         refresh {refresh}\n"
    )
}

/// What a per-call child is sent for [`settings_file`]`(token, …)` at a refresh of a minute:
/// typed by the manifest, the duration in milliseconds, `retries` its default.
fn sent_settings(token: &str) -> serde_json::Value {
    serde_json::json!({
        "token": token,
        "boards": ["看板 one", "two words"],
        "refresh": 60_000,
        "retries": 3,
    })
}

/// `note`'s `by` default, as the manifest declares it: who a call is by when it says no one,
/// the way a tracker's member action defaults to its token's own member.
const BY_DEFAULT: &str = "afkd-bot — 自分 ✓";

/// The env value the interval service passes, which its per-call children must see: wide
/// glyphs and spaces.
const PROBE: &str = "probe — 試験 ✓ two words";

/// The plugin's executable. Every request is logged to `calls.jsonl` as
/// `{"pid":…,"pwd":…,"probe":…,"request":…}`, before it is answered. `hello`, `finish` and
/// anything else are ok; the first `poll` hands over `kanban:1`, and every later one is
/// idle; a `call` touches `<label>.marker` for its first label, then is ok.
fn exec(home: &Path) -> String {
    let unit = serde_json::json!({"fire": true, "unit": {"id": "1", "key": "kanban:1"}});
    format!(
        r#"#!/bin/sh
dir='{dir}'
reply() {{ printf '%s\n' "$1"; }}
while IFS= read -r request; do
  printf '{{"pid":%s,"pwd":"%s","probe":"%s","request":%s}}\n' "$$" "$(pwd)" "$KANBAN_PROBE" "$request" >> "$dir/calls.jsonl"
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
    )
}

/// The v2 config: proc `ping` calls `note`; `digest`, an interval service with a `work_dir`
/// and an `env`, calls it from its `on_run` and then calls `ping()`, once, behind a
/// sentinel; `develop`, a service of the plugin's own kind, calls it from its `on_run` for
/// the card it is handed.
fn config(home: &Path) -> String {
    format!(
        r#"import "afkd"; import "std:fs"; import "svc:interval"

import "@test/kanban"

ping :: proc() {{
  _ = kanban.note("from a proc — プロック ✓", labels=["proc"])
}}

digest :: service(interval) {{
  every    200ms
  work_dir "{work}"
  env      {{ KANBAN_PROBE: "{PROBE}" }}

  on_run proc(run: afkd.Run) {{
    if fs.is_file("{sentinel}") {{ return }}
    $ touch '{sentinel}'
    _ = kanban.note("from on_run — #{{run.id}}", labels=["on_run"])
    ping()
  }}
}}

develop :: service(kanban) {{
  board        "https://kanban.example/b/42/看板"
  every        100ms
  max_attempts 1

  on_run proc(run: afkd.Run, card: kanban.Card) {{
    _ = kanban.note("from the trigger — #{{card.key}}", labels=["trigger"])
  }}
}}
"#,
        work = work_dir(home).display(),
        sentinel = home.join("digest.sentinel").display(),
    )
}

/// The digest's `work_dir`, its name carrying a space.
fn work_dir(home: &Path) -> std::path::PathBuf {
    home.join("digest work")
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

/// A home holding `@test/kanban` running [`exec`], its [`settings_file`] at [`TOKEN`], and
/// `config` of the home.
fn home_with(config: fn(&Path) -> String) -> tempfile::TempDir {
    let home = tempfile::TempDir::new().expect("tempdir");
    std::fs::create_dir_all(config_dir(home.path())).expect("mk the config dir");
    std::fs::create_dir_all(work_dir(home.path())).expect("mk the work dir");
    std::fs::write(daemon_afk(home.path()), config(home.path())).expect("write config");
    write_settings(home.path(), &settings_file(TOKEN, "1m"));
    let plugin = plugins_root(home.path()).join("@test").join("kanban");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), MANIFEST).expect("write the manifest");
    let exec_path = plugin.join("afkd-kanban");
    write_executable(&exec_path, exec(home.path()));
    home
}

/// Writes `body` as the plugin's settings file.
fn write_settings(home: &Path, body: &str) {
    let path = plugins_root(home).join("@test").join("kanban.afk");
    std::fs::create_dir_all(path.parent().expect("has a parent")).expect("mk the scope dir");
    std::fs::write(path, body).expect("write the settings file");
}

/// Every request the plugin logged, decoded, in order.
fn recorded(home: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(home.join("calls.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("each logged request is one JSON line"))
        .collect()
}

#[test]
fn an_action_runs_from_any_slot_over_a_child_of_its_own_or_its_trigger_child() {
    let home = home_with(config);
    let dir = home.path();
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let daemon = spawn_headless(dir, &[]);
    let markers = ["on_run", "proc", "trigger"].map(|label| dir.join(format!("{label}.marker")));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !markers.iter().all(|m| m.exists()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(10));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        markers.iter().all(|m| m.exists()),
        "not every call reached the plugin; stderr=\n{said}"
    );

    let logged = recorded(dir);
    let calls: Vec<&serde_json::Value> = logged
        .iter()
        .filter(|l| l["request"]["call"] == "call")
        .collect();
    let label = |l: &serde_json::Value| {
        l["request"]["args"]["labels"][0]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    assert_eq!(
        calls.iter().map(|l| label(l)).collect::<BTreeSet<_>>(),
        BTreeSet::from(["on_run", "proc", "trigger"].map(String::from)),
        "one call per slot: {logged:#?}"
    );
    assert_eq!(calls.len(), 3, "and only one each: {logged:#?}");
    let by = |want: &str| {
        *calls
            .iter()
            .find(|l| label(l) == want)
            .expect("found above")
    };
    let requests_of = |pid: &serde_json::Value| -> Vec<&serde_json::Value> {
        logged
            .iter()
            .filter(|l| &l["pid"] == pid)
            .map(|l| &l["request"])
            .collect()
    };

    // The interval service's two calls: each its own child, which was asked that one call
    // and nothing else — no `hello` — in the digest's `work_dir`, with the digest's `env`.
    let work = work_dir(dir).to_string_lossy().into_owned();
    for (want, text) in [
        ("on_run", "from on_run — "),
        ("proc", "from a proc — プロック ✓"),
    ] {
        let line = by(want);
        assert_eq!(
            requests_of(&line["pid"]),
            [&line["request"]],
            "`{want}`'s child received only its call: {logged:#?}"
        );
        let request = &line["request"];
        assert_eq!(request["proto"], 2, "{request}");
        assert_eq!(request["action"], "note");
        assert_eq!(request["args"]["labels"], serde_json::json!([want]));
        assert_eq!(request["args"]["by"], BY_DEFAULT, "{request}");
        assert!(
            request["args"]["text"]
                .as_str()
                .is_some_and(|t| t.starts_with(text)),
            "{request}"
        );
        assert_eq!(line["pwd"], work.as_str(), "{line}");
        assert_eq!(line["probe"], PROBE, "{line}");
        // The plugin's own settings file, typed, and nothing of the service's.
        assert_eq!(request["settings"], sent_settings(TOKEN), "{request}");
    }
    assert_ne!(
        by("on_run")["pid"],
        by("proc")["pid"],
        "one child per call, nothing pooled"
    );

    // The trigger service's call: over the child that was greeted and polled, in the
    // trigger wire's own shape, which carries no `proto`.
    let trigger = by("trigger");
    let calls_of_trigger: Vec<&str> = requests_of(&trigger["pid"])
        .iter()
        .filter_map(|r| r["call"].as_str())
        .collect();
    assert!(
        calls_of_trigger.starts_with(&["hello", "poll"]) && calls_of_trigger.contains(&"call"),
        "{calls_of_trigger:?}"
    );
    let request = &trigger["request"];
    assert!(request.get("proto").is_none(), "{request}");
    assert!(
        request.get("settings").is_none(),
        "a trigger child's settings came in its `hello`: {request}"
    );
    assert!(
        request.get("state_dir").is_none(),
        "a trigger child's state directory came in its `hello`: {request}"
    );

    // The plugin's one state directory, handed to the trigger child in its `hello` and to
    // each child for one call in its request, made `0700` before either started.
    let state = plugin_state_dir(dir, "@test/kanban");
    let hello = logged
        .iter()
        .find(|l| l["pid"] == trigger["pid"] && l["request"]["call"] == "hello")
        .expect("the trigger child was greeted");
    for request in [
        &hello["request"],
        &by("on_run")["request"],
        &by("proc")["request"],
    ] {
        assert_eq!(
            request["state_dir"].as_str().map(Path::new),
            Some(state.as_path()),
            "{request}"
        );
    }
    let mode = std::fs::symlink_metadata(&state)
        .expect("the state directory is made")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700, "{mode:o}");
    assert_eq!(
        request["args"],
        serde_json::json!({
            "text": "from the trigger — kanban:1",
            "by": BY_DEFAULT,
            "labels": ["trigger"],
        })
    );

    // The negative control: with the plugin gone the same config cannot even validate, so
    // none of the above passed on calls that were never plugin actions.
    std::fs::remove_dir_all(plugins_root(dir).join("@test")).expect("uninstall");
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        format!("{out}{err}").contains("not installed"),
        "{out}{err}"
    );
}

/// `@test/chat`'s proto 2 manifest: the handle type `Message` with fields `chat` and
/// `body`, a claiming main trigger kind `message` whose `on_run` is passed one, `send(chat,
/// body)`, which returns the `Message` it sent, and `edit(message, body)` and
/// `delete(message)`, which take one.
const CHAT_MANIFEST: &str = r#"name = "@test/chat"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-chat"
exec = "afkd-chat"

[[handle]]
name = "Message"
field = [ { name = "chat", type = "str" }, { name = "body", type = "str" } ]

[[kind]]
name = "message"
role = "trigger"
main = true
claims = true

  [[kind.setting]]
  name = "chat"
  type = "str"
  required = true

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "message", type = "Message" } ]

[[action]]
name = "send"
returns = "Message"
param = [
  { name = "chat", type = "str", required = true },
  { name = "body", type = "str", required = true },
]

[[action]]
name = "edit"
param = [
  { name = "message", type = "Message", required = true },
  { name = "body", type = "str", required = true },
]

[[action]]
name = "delete"
param = [ { name = "message", type = "Message", required = true } ]
"#;

/// The body `@test/chat` says each message it sends has: its own words, not the config's,
/// so a read of `msg.body` shows the field crossed the wire.
const SENT_BODY: &str = "klart — 完了 ✓";

/// What `@test/chat` refuses a send to chat `nowhere` with.
const NOT_FOUND: &str = "chat not found — 見つからない";

/// `@test/chat`'s executable. Every request is logged to `calls.jsonl` as
/// `{"pid":…,"request":…}` before it is answered. The first `poll` hands over message
/// `chat:in-1`, every later one is idle; a `send` to `nowhere` is refused with
/// [`NOT_FOUND`], any other answers with message `chat:-100/4711`, whose body is
/// [`SENT_BODY`]; everything else is ok.
fn chat_exec(home: &Path) -> String {
    let unit = serde_json::json!({"fire": true, "unit": {"id": "in-1", "key": "chat:in-1",
        "fields": {"chat": "-100", "body": "hej — 受信 ✓"}}});
    let sent = serde_json::json!({"ok": true, "handle": {"id": "4711", "key": "chat:-100/4711",
        "fields": {"chat": "-100", "body": SENT_BODY}}});
    let refused = serde_json::json!({"ok": false, "error": NOT_FOUND});
    format!(
        r#"#!/bin/sh
dir='{dir}'
reply() {{ printf '%s\n' "$1"; }}
while IFS= read -r request; do
  printf '{{"pid":%s,"request":%s}}\n' "$$" "$request" >> "$dir/calls.jsonl"
  case "$request" in
    '{{"call":"poll"'*)
      if [ -e "$dir/polled" ]; then reply '{{"fire":false}}'; else : > "$dir/polled"; reply '{unit}'; fi ;;
    '{{"call":"hello"'*) reply '{{"ok":true,"proto":2}}' ;;
    *'"action":"send"'*'"chat":"nowhere"'*) reply '{refused}' ;;
    *'"action":"send"'*) reply '{sent}' ;;
    *) reply '{{"ok":true}}' ;;
  esac
done
"#,
        dir = home.display(),
    )
}

/// The config over `@test/chat`: `notify`, an interval service, sends once behind a sentinel
/// and edits what it sent, then sends to `nowhere` and writes the refusal to
/// `refused.txt`; `relay`, a service of the plugin's own kind, sends, then deletes the
/// message it was handed and the one it sent.
fn chat_config(home: &Path) -> String {
    format!(
        r##"import "afkd"; import "std:fs"; import "svc:interval"

import "@test/chat"

notify :: service(interval) {{
  every 200ms

  on_run proc(run: afkd.Run) {{
    if fs.is_file("{sentinel}") {{ return }}
    $ touch '{sentinel}'
    match chat.send("-100", "klart") {{
      Ok(msg) => {{
        _ = chat.edit(msg, "#{{msg.body}} nu")
      }}
      Err(e) => fail(e.message)
    }}
    lost := chat.send("nowhere", "lost")
    match lost {{
      Ok(msg) => fail("sent to nowhere: #{{msg.key}}")
      Err(e) => {{
        $ printf '%s' #{{e.message}} > '{refused}'
      }}
    }}
  }}
}}

relay :: service(chat) {{
  chat         "-100"
  every        100ms
  max_attempts 1

  on_run proc(run: afkd.Run, message: chat.Message) {{
    sent := ok(chat.send(message.chat, "seen")) ?? fail("not sent")
    for m in [message, sent] {{
      _ = chat.delete(m)
    }}
  }}
}}
"##,
        sentinel = home.join("notify.sentinel").display(),
        refused = home.join("refused.txt").display(),
    )
}

/// A home holding `@test/chat` running [`chat_exec`], and [`chat_config`].
fn chat_home() -> tempfile::TempDir {
    let home = tempfile::TempDir::new().expect("tempdir");
    std::fs::create_dir_all(config_dir(home.path())).expect("mk the config dir");
    std::fs::write(daemon_afk(home.path()), chat_config(home.path())).expect("write config");
    let plugin = plugins_root(home.path()).join("@test").join("chat");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), CHAT_MANIFEST).expect("write the manifest");
    write_executable(&plugin.join("afkd-chat"), chat_exec(home.path()));
    home
}

#[test]
fn a_returning_action_hands_back_the_message_it_sent() {
    let home = chat_home();
    let dir = home.path();
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let refused = dir.join("refused.txt");
    let action_calls = |action: &str| -> Vec<serde_json::Value> {
        recorded(dir)
            .into_iter()
            .filter(|l| l["request"]["action"] == action)
            .collect()
    };
    let daemon = spawn_headless(dir, &[]);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !(refused.exists()
        && action_calls("edit").len() == 1
        && action_calls("delete").len() == 2)
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(10));
    let said = String::from_utf8_lossy(&out.stderr);
    let logged = recorded(dir);

    // Over a per-call child: the message `send` answered with is the one `edit` acts on,
    // its body read off the reply, and a refused send is the result's `Err`.
    let edits = action_calls("edit");
    assert_eq!(edits.len(), 1, "one edit; stderr=\n{said}\n{logged:#?}");
    assert_eq!(edits[0]["request"]["proto"], 2, "{}", edits[0]);
    assert_eq!(
        edits[0]["request"]["args"],
        serde_json::json!({
            "message": {"id": "4711", "key": "chat:-100/4711"},
            "body": format!("{SENT_BODY} nu"),
        })
    );
    assert_eq!(
        std::fs::read_to_string(&refused).ok().as_deref(),
        Some(NOT_FOUND),
        "stderr=\n{said}"
    );

    // Over the trigger child: the message it was handed and the one it sent are one type,
    // each deleted as the item it names, in the order the list holds them.
    let trigger_pid = logged
        .iter()
        .find(|l| l["request"]["call"] == "hello")
        .map(|l| l["pid"].clone())
        .expect("the trigger child was greeted");
    let deletes = action_calls("delete");
    assert_eq!(
        deletes
            .iter()
            .map(|l| (&l["pid"], &l["request"]["args"]["message"]))
            .collect::<Vec<_>>(),
        [
            (
                &trigger_pid,
                &serde_json::json!({"id": "in-1", "key": "chat:in-1"})
            ),
            (
                &trigger_pid,
                &serde_json::json!({"id": "4711", "key": "chat:-100/4711"})
            ),
        ],
        "stderr=\n{said}\n{logged:#?}"
    );

    // The negative control: with the plugin gone the same config cannot even validate.
    std::fs::remove_dir_all(plugins_root(dir).join("@test")).expect("uninstall");
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        format!("{out}{err}").contains("not installed"),
        "{out}{err}"
    );
}

/// `@test/tracker`'s proto 2 manifest: the handle type `Issue` with field `title`,
/// `issues(team)`, which returns a list of them, and two actions that take a second
/// `Issue`: `relate(team, issue, other)` by position after a value, and `move_to(team,
/// issue, ~after)` by name, optional.
const TRACKER_MANIFEST: &str = r#"name = "@test/tracker"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-tracker"
exec = "afkd-tracker"

[[handle]]
name = "Issue"
field = [ { name = "title", type = "str" } ]

[[action]]
name = "issues"
returns = "list[Issue]"
param = [ { name = "team", type = "str", required = true } ]

[[action]]
name = "relate"
param = [
  { name = "team", type = "str", required = true },
  { name = "issue", type = "Issue", required = true },
  { name = "other", type = "Issue", required = true },
]

[[action]]
name = "move_to"
param = [
  { name = "team", type = "str", required = true },
  { name = "issue", type = "Issue", required = true },
  { name = "after", type = "Issue", named_only = true },
]
"#;

/// The team the tracker config passes every action, wide and with a space.
const TEAM: &str = "ENG — エンジ";

/// The three issues `@test/tracker` lists, as `(id, key, title)`: each `id` apart from its
/// `key`, so the record shows both crossed back, and titles wide, multi-line and quoted.
const ISSUES: [(&str, &str, &str); 3] = [
    ("a1b2", "ENG-421", "デプロイ the staging box"),
    ("c3d4", "ENG-430", "flaky login test — 再試行\nsecond line"),
    ("e5f6", "ENG-431", "\"quoted\" `$(id)` ✓"),
];

/// `@test/tracker`'s executable: every request is logged to `calls.jsonl` as
/// `{"pid":…,"request":…}` before it is answered; `issues` answers with [`ISSUES`], each with
/// its `title` field, and everything else is ok.
fn tracker_exec(home: &Path) -> String {
    let handles: Vec<serde_json::Value> = ISSUES
        .iter()
        .map(|(id, key, title)| serde_json::json!({"id": id, "key": key, "fields": {"title": title}}))
        .collect();
    let listed = serde_json::json!({"ok": true, "handles": handles});
    format!(
        r#"#!/bin/sh
dir='{dir}'
reply() {{ printf '%s\n' "$1"; }}
while IFS= read -r request; do
  printf '{{"pid":%s,"request":%s}}\n' "$$" "$request" >> "$dir/calls.jsonl"
  case "$request" in
    *'"action":"issues"'*) reply '{listed}' ;;
    *) reply '{{"ok":true}}' ;;
  esac
done
"#,
        dir = home.display(),
    )
}

/// The config over `@test/tracker`: `order`, an interval service, runs once behind a
/// sentinel. It lists the team's issues, moves the first, then relates each other one to it
/// and moves it after it, and writes the titles it read to `titles.txt`.
fn tracker_config(home: &Path) -> String {
    format!(
        r#"import "afkd"; import "std:fs"; import "std:list"; import "svc:interval"

import "@test/tracker"

TEAM :: "{TEAM}"

order :: service(interval) {{
  every 200ms

  on_run proc(run: afkd.Run) {{
    if fs.is_file("{sentinel}") {{ return }}
    $ touch '{sentinel}'
    issues := ok(tracker.issues(TEAM)) ?? fail("no issues")
    lead := issues[0] ?? fail("no lead")
    _ = tracker.move_to(TEAM, lead)
    for issue in list.slice(issues, 1) {{
      _ = tracker.relate(TEAM, issue, lead)
      _ = tracker.move_to(TEAM, issue, after=lead)
    }}
    for issue in issues {{
      $ printf '%s|' #{{issue.title}} >> '{titles}'
    }}
  }}
}}
"#,
        sentinel = home.join("order.sentinel").display(),
        titles = home.join("titles.txt").display(),
    )
}

#[test]
fn a_listing_action_hands_each_item_to_a_two_handle_action() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let dir = home.path();
    std::fs::create_dir_all(config_dir(dir)).expect("mk the config dir");
    std::fs::write(daemon_afk(dir), tracker_config(dir)).expect("write config");
    let plugin = plugins_root(dir).join("@test").join("tracker");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), TRACKER_MANIFEST).expect("write the manifest");
    write_executable(&plugin.join("afkd-tracker"), tracker_exec(dir));
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(0), "the config loads:\n{out}{err}");

    let titles = dir.join("titles.txt");
    let wanted = ISSUES.map(|(_, _, title)| title).join("|") + "|";
    let daemon = spawn_headless(dir, &[]);
    let deadline = Instant::now() + Duration::from_secs(20);
    while std::fs::read_to_string(&titles).ok().as_deref() != Some(wanted.as_str())
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(10));
    let said = String::from_utf8_lossy(&out.stderr);
    let logged = recorded(dir);

    // Every element of the list read as an `Issue`, its field as the plugin sent it.
    assert_eq!(
        std::fs::read_to_string(&titles).ok(),
        Some(wanted),
        "stderr=\n{said}\n{logged:#?}"
    );
    // Each handle crosses back as its `id` and `key` alone, in whichever parameter takes it,
    // and an absent optional one is left out.
    let handle = |n: usize| serde_json::json!({"id": ISSUES[n].0, "key": ISSUES[n].1});
    let calls: Vec<(&serde_json::Value, &serde_json::Value)> = logged
        .iter()
        .map(|l| (&l["request"]["action"], &l["request"]["args"]))
        .collect();
    assert_eq!(
        calls,
        [
            (
                &serde_json::json!("issues"),
                &serde_json::json!({"team": TEAM})
            ),
            (
                &serde_json::json!("move_to"),
                &serde_json::json!({"team": TEAM, "issue": handle(0)})
            ),
            (
                &serde_json::json!("relate"),
                &serde_json::json!({"team": TEAM, "issue": handle(1), "other": handle(0)})
            ),
            (
                &serde_json::json!("move_to"),
                &serde_json::json!({"team": TEAM, "issue": handle(1), "after": handle(0)})
            ),
            (
                &serde_json::json!("relate"),
                &serde_json::json!({"team": TEAM, "issue": handle(2), "other": handle(0)})
            ),
            (
                &serde_json::json!("move_to"),
                &serde_json::json!({"team": TEAM, "issue": handle(2), "after": handle(0)})
            ),
        ],
        "stderr=\n{said}"
    );
    // Each call went to a child of its own: six pids, none of them greeted.
    let pids: BTreeSet<String> = logged.iter().map(|l| l["pid"].to_string()).collect();
    assert_eq!(pids.len(), 6, "{logged:#?}");
    assert!(
        logged.iter().all(|l| l["request"]["call"] == "call"),
        "{logged:#?}"
    );
}

/// `@test/vault`'s proto 2 manifest: the struct `Account`, whose `token` is secret and whose
/// `url` defaults, and one action, `open(account)`, which takes it.
const VAULT_MANIFEST: &str = r#"name = "@test/vault"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-vault"
exec = "afkd-vault"

[[struct]]
name = "Account"

  [[struct.field]]
  name = "token"
  type = "str"
  secret = true

  [[struct.field]]
  name = "url"
  type = "str"
  default = "https://vault.example.com/秘密"

[[action]]
name = "open"

  [[action.param]]
  name = "account"
  type = "Account"
  required = true
"#;

/// The first token, which the account is built with.
const VAULT_TOKEN: &str = "vtok-first-0123456789 — 秘密";

/// The second token, which a copy of the account is assigned. Its `'` is written `'\''` in the
/// `$` line that echoes it, a form afkd masks as it masks the text.
const VAULT_OTHER: &str = "vtok-second-it's-9876543210";

/// `@test/vault`'s executable, as careless as a plugin can be with a secret: it writes every
/// request it reads to its stderr, then refuses the call, quoting the token it was sent.
const VAULT_EXEC: &str = r#"#!/bin/sh
while IFS= read -r request; do
  printf 'vault read %s\n' "$request" >&2
  token=$(printf '%s\n' "$request" | sed -n 's/.*"token":"\([^"]*\)".*/\1/p')
  printf '{"ok":false,"error":"refused %s"}\n' "$token"
done
"#;

/// The config: `safe`, an interval service that keeps its runs, builds an account from
/// `VAULT_TOKEN`, prints its token, assigns a copy's token from `VAULT_OTHER`, prints that,
/// and fails with the vault's refusal of the copy, once, behind a sentinel.
fn vault_config(home: &Path) -> String {
    format!(
        r#"import "afkd"; import "std:env"; import "std:fs"; import "svc:interval"

import "@test/vault"

safe :: service(interval) {{
  every     200ms
  keep_runs Always

  on_run proc(run: afkd.Run) {{
    if fs.is_file("{sentinel}") {{ return }}
    $ touch '{sentinel}'
    account := vault.Account{{ token: env.get("VAULT_TOKEN") ?? fail("VAULT_TOKEN is unset") }}
    $ echo using #{{account.token}}
    mut copy := account
    copy.token = env.get("VAULT_OTHER") ?? fail("VAULT_OTHER is unset")
    $ echo now #{{copy.token}}
    match vault.open(copy) {{
      Ok() => {{ }}
      Err(e) => fail("vault.open: #{{e.message}}")
    }}
  }}
}}
"#,
        sentinel = home.join("safe.sentinel").display(),
    )
}

#[test]
fn a_secret_field_is_never_printed_even_by_a_failed_call() {
    // A plugin struct's `secret` field (reference §13.3) is shown as `***` in everything afkd
    // writes: the daemon's transcript and console, the run's `run.log` and `trace.jsonl`,
    // `afk runs`, `afk trace` and `afk top`. Here a token is built into an account, a
    // second one is assigned to a copy's field, both are echoed, and the plugin writes the
    // request to its stderr and refuses quoting the token, which fails the run. The commands
    // and the plugin still get the real tokens.
    let home = tempfile::TempDir::new().expect("tempdir");
    let dir = home.path();
    std::fs::create_dir_all(config_dir(dir)).expect("mk the config dir");
    std::fs::write(daemon_afk(dir), vault_config(dir)).expect("write config");
    let plugin = plugins_root(dir).join("@test").join("vault");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), VAULT_MANIFEST).expect("write the manifest");
    write_executable(&plugin.join("afkd-vault"), VAULT_EXEC);
    let env = [("VAULT_TOKEN", VAULT_TOKEN), ("VAULT_OTHER", VAULT_OTHER)];
    let out = run_subcommand_args_with_env(dir, &["validate"], &env);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the config loads:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let daemon = spawn_headless_with_env(dir, &[], &env);
    let failed = || {
        run_logs(dir, "safe")
            .iter()
            .any(|log| std::fs::read_to_string(log).is_ok_and(|text| text.contains("vault.open:")))
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while !failed() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    if !failed() {
        signal_child(&daemon, libc::SIGINT);
        let out = wait_or_kill(daemon, Duration::from_secs(10));
        panic!(
            "the run never failed on the refusal; log=\n{}\nstderr=\n{}",
            std::fs::read_to_string(daemon_log(dir)).unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // The surfaces a client reads while the daemon runs.
    let runs = run_subcommand_args_with_env(dir, &["runs", "safe"], &[]);
    let runs = String::from_utf8_lossy(&runs.stdout).into_owned();
    let run_id = runs
        .lines()
        .find(|line| line.split_whitespace().next() == Some("safe"))
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_else(|| panic!("`afk runs` lists the run:\n{runs}"))
        .to_owned();
    let trace = run_subcommand_args_with_env(dir, &["trace", &format!("safe/{run_id}")], &[]);
    let trace = String::from_utf8_lossy(&trace.stdout).into_owned();
    let top = spawn_captured(dir, &["top"]);
    assert!(
        top.wait_until(Duration::from_secs(10), |screen| screen.contains("safe")),
        "`afk top` shows the service:\n{}",
        top.screen()
    );
    let frame = top.screen();
    drop(top);
    signal_child(&daemon, libc::SIGINT);
    let console = wait_or_kill(daemon, Duration::from_secs(10));
    let console = format!(
        "{}{}",
        String::from_utf8_lossy(&console.stdout),
        String::from_utf8_lossy(&console.stderr)
    );

    let transcript = std::fs::read_to_string(daemon_log(dir)).unwrap_or_default();
    let read_all = |paths: Vec<std::path::PathBuf>| -> String {
        paths
            .iter()
            .map(|path| std::fs::read_to_string(path).unwrap_or_default())
            .collect()
    };
    let run_logs = read_all(run_logs(dir, "safe"));
    let traces = read_all(run_traces(dir, "safe"));
    let surfaces = [
        ("the daemon log", &transcript),
        ("the console", &console),
        ("run.log", &run_logs),
        ("trace.jsonl", &traces),
        ("afk runs", &runs),
        ("afk trace", &trace),
        ("afk top", &frame),
    ];
    // No part of either token shows, in any form afkd writes it in: the second one's `'`
    // is written `'\''` in its `$` line.
    let parts = ["vtok-first", "vtok-second", "0123456789", "9876543210"];
    assert!(parts
        .iter()
        .all(|part| VAULT_TOKEN.contains(part) || VAULT_OTHER.contains(part)));
    for (surface, text) in surfaces {
        for part in parts {
            assert!(!text.contains(part), "{surface} shows {part}:\n{text}");
        }
    }
    // Each place a token would have shown holds the mask: the failure line, both echoes'
    // nodes and the plugin's own stderr.
    for (surface, text) in [("the console", &console), ("run.log", &run_logs)] {
        assert!(
            text.contains("vault.open: refused ***"),
            "the failure line in {surface}:\n{text}"
        );
    }
    for echo in ["echo using '***'", "echo now '***'"] {
        assert!(traces.contains(echo), "the {echo} node:\n{traces}");
    }
    assert!(
        run_logs.contains("\"token\":\"***\""),
        "the plugin's stderr:\n{run_logs}"
    );
    assert!(
        run_logs.contains("using ***") && run_logs.contains("now ***"),
        "the echoes' output:\n{run_logs}"
    );
}

/// `@test/desk`'s proto 2 manifest: the handle type `Ticket`, whose `estimate` is an `int?`
/// and whose `due` is a `time`, `fetch(id)`, which returns the `Ticket` it found, and
/// `touch(ticket, ~estimate)`, whose named-only `estimate` is an `int?`.
const DESK_MANIFEST: &str = r#"name = "@test/desk"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-desk"
exec = "afkd-desk"

[[handle]]
name = "Ticket"
field = [ { name = "estimate", type = "int?" }, { name = "due", type = "time" } ]

[[action]]
name = "fetch"
returns = "Ticket"
param = [ { name = "id", type = "str", required = true } ]

[[action]]
name = "touch"

  [[action.param]]
  name = "ticket"
  type = "Ticket"
  required = true

  [[action.param]]
  name = "estimate"
  type = "int?"
  named_only = true
"#;

/// The `due` `@test/desk` sends, in unix milliseconds: 2026-01-01T12:00:00.123Z, which afkd
/// reads to the whole second.
const DUE_MS: i64 = 1_767_268_800_123;

/// `@test/desk`'s executable. Every request is logged to `calls.jsonl` as `{"request":…}`
/// before it is answered. A `fetch` answers with ticket `desk:T-1`, whose `estimate` is
/// `null` and whose `due` is [`DUE_MS`]; everything else is ok.
fn desk_exec(home: &Path) -> String {
    let fetched = serde_json::json!({"ok": true, "handle": {"id": "T-1", "key": "desk:T-1",
        "fields": {"estimate": null, "due": DUE_MS}}});
    format!(
        r#"#!/bin/sh
dir='{dir}'
reply() {{ printf '%s\n' "$1"; }}
while IFS= read -r request; do
  printf '{{"request":%s}}\n' "$request" >> "$dir/calls.jsonl"
  case "$request" in
    *'"action":"fetch"'*) reply '{fetched}' ;;
    *) reply '{{"ok":true}}' ;;
  esac
done
"#,
        dir = home.display(),
    )
}

/// The config over `@test/desk`: `triage`, an interval service that keeps its runs, fetches
/// ticket `T-1` once, behind a sentinel, prints its estimate, narrowed after a check, and its
/// due time against `time.now()`, then touches it once leaving `estimate` out and once
/// passing `nil`.
fn desk_config(home: &Path) -> String {
    format!(
        r#"import "afkd"; import "std:fs"; import "std:int"; import "std:time"; import "svc:interval"

import "@test/desk"

triage :: service(interval) {{
  every     200ms
  keep_runs Always

  on_run proc(run: afkd.Run) {{
    if fs.is_file("{sentinel}") {{ return }}
    $ touch '{sentinel}'
    ticket := ok(desk.fetch("T-1")) ?? fail("not fetched")
    estimate := ticket.estimate
    if estimate == nil {{
      $ echo estimate: none
    }} else {{
      points: int = estimate
      $ echo estimate: #{{int.to_str(points)}}
    }}
    if ticket.due < time.now() {{
      $ echo due #{{time.to_str(ticket.due)}} past
    }} else {{
      $ echo due #{{time.to_str(ticket.due)}} ahead
    }}
    _ = desk.touch(ticket)
    _ = desk.touch(ticket, estimate=nil)
  }}
}}
"#,
        sentinel = home.join("triage.sentinel").display(),
    )
}

#[test]
fn a_returned_handle_reads_a_null_optional_field_and_a_time() {
    // A plugin's handle field typed `int?` and sent `null` reads `nil`, and one typed `time`
    // crosses as unix milliseconds and reads as a `time.Time`, interpolated in the daemon's
    // zone; a named-only `int?` parameter left out sends no key, and passed `nil` sends
    // `null`, so a plugin tells "keep it" from "clear it".
    let home = tempfile::TempDir::new().expect("tempdir");
    let dir = home.path();
    std::fs::create_dir_all(config_dir(dir)).expect("mk the config dir");
    std::fs::write(daemon_afk(dir), desk_config(dir)).expect("write config");
    let plugin = plugins_root(dir).join("@test").join("desk");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), DESK_MANIFEST).expect("write the manifest");
    write_executable(&plugin.join("afkd-desk"), desk_exec(dir));
    let env = [("TZ", "UTC")];
    let out = run_subcommand_args_with_env(dir, &["validate"], &env);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the config loads:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let touches = || -> Vec<serde_json::Value> {
        recorded(dir)
            .into_iter()
            .filter(|l| l["request"]["action"] == "touch")
            .map(|l| l["request"]["args"].clone())
            .collect()
    };
    let daemon = spawn_headless_with_env(dir, &[], &env);
    let deadline = Instant::now() + Duration::from_secs(20);
    while touches().len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(10));
    let said = String::from_utf8_lossy(&out.stderr);
    let log: String = run_logs(dir, "triage")
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap_or_default())
        .collect();

    // The `null` estimate read `nil`, and the time read to its whole second, which is past.
    assert!(
        log.contains("estimate: none"),
        "run.log=\n{log}\nstderr=\n{said}"
    );
    assert!(
        log.contains("due 2026-01-01T12:00:00+00:00 past"),
        "run.log=\n{log}\nstderr=\n{said}"
    );
    // The ticket crosses back as its id and key; `estimate` left out is no key, `nil` is
    // `null`.
    let ticket = serde_json::json!({"id": "T-1", "key": "desk:T-1"});
    assert_eq!(
        touches(),
        [
            serde_json::json!({"ticket": ticket}),
            serde_json::json!({"ticket": ticket, "estimate": null}),
        ],
        "run.log=\n{log}\nstderr=\n{said}"
    );
}

/// `@test/meter`'s proto 2 manifest: actions that return a value of a type the manifest
/// writes, `links(id)` a `list[str]`, `estimate(id)` an `int?`, `opened(id)` a `time` and
/// `size(id)` an `int`.
const METER_MANIFEST: &str = r#"name = "@test/meter"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-meter"
exec = "afkd-meter"

[[action]]
name = "links"
returns = "list[str]"
param = [ { name = "id", type = "str", required = true } ]

[[action]]
name = "estimate"
returns = "int?"
param = [ { name = "id", type = "str", required = true } ]

[[action]]
name = "opened"
returns = "time"
param = [ { name = "id", type = "str", required = true } ]

[[action]]
name = "size"
returns = "int"
param = [ { name = "id", type = "str", required = true } ]
"#;

/// The urls `@test/meter`'s `links` answers with: one holding a space, one wide glyphs and a
/// dash.
const LINKS: [&str; 2] = [
    "https://uploads.example.com/a b.png",
    "https://uploads.example.com/ログ — 決済.txt",
];

/// `@test/meter`'s executable. Every request is logged to `calls.jsonl` as `{"request":…}`
/// before it is answered: `links` with [`LINKS`], `estimate` with a `null` value, `opened`
/// with [`DUE_MS`], and `size` with a string, which its manifest's `int` makes malformed.
fn meter_exec(home: &Path) -> String {
    let links = serde_json::json!({"ok": true, "value": LINKS});
    format!(
        r#"#!/bin/sh
dir='{dir}'
reply() {{ printf '%s\n' "$1"; }}
while IFS= read -r request; do
  printf '{{"request":%s}}\n' "$request" >> "$dir/calls.jsonl"
  case "$request" in
    *'"action":"links"'*) reply '{links}' ;;
    *'"action":"estimate"'*) reply '{{"ok":true,"value":null}}' ;;
    *'"action":"opened"'*) reply '{{"ok":true,"value":{DUE_MS}}}' ;;
    *'"action":"size"'*) reply '{{"ok":true,"value":"big"}}' ;;
    *) reply '{{"ok":true}}' ;;
  esac
done
"#,
        dir = home.display(),
    )
}

/// The config over `@test/meter`: `audit`, an interval service that keeps its runs and,
/// once, behind a sentinel, prints each link, the estimate after a `nil` check, the time it
/// was opened, and the size or the `Err` its call gave, then touches `audit.done`.
fn meter_config(home: &Path) -> String {
    format!(
        r##"import "afkd"; import "std:fs"; import "std:int"; import "std:time"; import "svc:interval"

import "@test/meter"

audit :: service(interval) {{
  every     200ms
  keep_runs Always

  on_run proc(run: afkd.Run) {{
    if fs.is_file("{sentinel}") {{ return }}
    $ touch '{sentinel}'
    links := ok(meter.links("T-1")) ?? fail("no links")
    for link in links {{
      $ echo link: #{{link}}
    }}
    estimate := ok(meter.estimate("T-1"))
    if estimate == nil {{
      $ echo estimate: none
    }} else {{
      points: int = estimate
      $ echo estimate: #{{int.to_str(points)}}
    }}
    opened := ok(meter.opened("T-1")) ?? fail("not opened")
    $ echo opened #{{time.to_str(opened)}}
    size := match meter.size("T-1") {{
      Ok(n) => "#{{int.to_str(n)}}"
      Err(e) => "refused: #{{e.message}}"
    }}
    $ echo size #{{size}}
    $ touch '{done}'
  }}
}}
"##,
        sentinel = home.join("audit.sentinel").display(),
        done = home.join("audit.done").display(),
    )
}

#[test]
fn an_action_returns_a_list_a_nil_a_time_and_a_malformed_value() {
    // An action may return any type a manifest writes: a `list[str]` reads as the list the
    // plugin sent, in its order, an `int?` answered `null` reads `nil`, a `time` crosses as
    // unix milliseconds read to the whole second, and an `int` answered with a string is a
    // malformed reply, the call's `Err`.
    let home = tempfile::TempDir::new().expect("tempdir");
    let dir = home.path();
    std::fs::create_dir_all(config_dir(dir)).expect("mk the config dir");
    std::fs::write(daemon_afk(dir), meter_config(dir)).expect("write config");
    let plugin = plugins_root(dir).join("@test").join("meter");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), METER_MANIFEST).expect("write the manifest");
    write_executable(&plugin.join("afkd-meter"), meter_exec(dir));
    let env = [("TZ", "UTC")];
    let out = run_subcommand_args_with_env(dir, &["validate"], &env);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the config loads:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let daemon = spawn_headless_with_env(dir, &[], &env);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !dir.join("audit.done").is_file() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(10));
    let said = String::from_utf8_lossy(&out.stderr);
    let log: String = run_logs(dir, "audit")
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap_or_default())
        .collect();

    // Each link is printed as the plugin sent it, in its order.
    let printed: Vec<&str> = log
        .lines()
        .filter_map(|line| line.split_once("[echo] link: ").map(|(_, link)| link))
        .collect();
    assert_eq!(printed, LINKS, "run.log=\n{log}\nstderr=\n{said}");
    assert!(
        log.contains("[echo] estimate: none"),
        "run.log=\n{log}\nstderr=\n{said}"
    );
    assert!(
        log.contains("[echo] opened 2026-01-01T12:00:00+00:00"),
        "run.log=\n{log}\nstderr=\n{said}"
    );
    assert!(
        log.contains(
            "[echo] size refused: it answered `size` with a `value` of \"big\", and its \
             manifest says it returns an int"
        ),
        "run.log=\n{log}\nstderr=\n{said}"
    );
    let asked: Vec<serde_json::Value> = recorded(dir)
        .into_iter()
        .map(|l| l["request"]["action"].clone())
        .collect();
    assert_eq!(
        asked,
        ["links", "estimate", "opened", "size"],
        "run.log=\n{log}\nstderr=\n{said}"
    );
}

/// `@test/bot`'s proto 2 manifest: a `Message` that holds its `Chat`, declared after it, and
/// the `Message?` it replies to; an `Account` whose `token` is secret, held by a `Workspace`;
/// a handle `Update` whose field is a `Message`; a claiming trigger kind passed one; and four
/// actions: `send` takes a `list[list[Button]]` and answers a `Message`, `photos` answers a
/// `list[list[PhotoSize]]`, `bad` answers a `Message` its plugin gets wrong, and `whoami`
/// takes the `Workspace`.
const BOT_MANIFEST: &str = r#"name = "@test/bot"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-bot"
exec = "afkd-bot"

[[struct]]
name = "Message"
field = [
  { name = "text", type = "str?" },
  { name = "chat", type = "Chat" },
  { name = "reply_to_message", type = "Message?" },
]

[[struct]]
name = "Chat"
field = [ { name = "id", type = "int" }, { name = "title", type = "str?" } ]

[[struct]]
name = "PhotoSize"
field = [ { name = "file_id", type = "str" } ]

[[struct]]
name = "Button"
field = [ { name = "text", type = "str" } ]

[[struct]]
name = "Account"
field = [ { name = "login", type = "str" }, { name = "token", type = "str", secret = true } ]

[[struct]]
name = "Workspace"
field = [ { name = "name", type = "str" }, { name = "owner", type = "Account" } ]

[[handle]]
name = "Update"
field = [ { name = "message", type = "Message" } ]

[[kind]]
name = "update"
role = "trigger"
main = true
claims = true

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "update", type = "Update" } ]

[[action]]
name = "send"
returns = "Message"
param = [
  { name = "chat", type = "Chat", required = true },
  { name = "keyboard", type = "list[list[Button]]", required = true },
]

[[action]]
name = "photos"
returns = "list[list[PhotoSize]]"
param = [ { name = "chat", type = "Chat", required = true } ]

[[action]]
name = "bad"
returns = "Message"
param = [ { name = "chat", type = "Chat", required = true } ]

[[action]]
name = "whoami"
param = [ { name = "workspace", type = "Workspace", required = true } ]
"#;

/// The token `@test/bot`'s config builds its account with, two structs inside the argument.
const BOT_TOKEN: &str = "btok-nested-0123456789 — 秘密";

/// `@test/bot`'s executable, as careless as a plugin can be with a secret: it writes every
/// request it reads to its stderr and logs it to `calls.jsonl`. Its first `poll` hands over a
/// message that replies to another, its second one that replies to none, and later ones are
/// idle; `send`, `photos` and `bad` answer as the manifest says, `bad` with a chat whose `id`
/// is a string, and `whoami` refuses quoting the account's token it was sent.
fn bot_exec(home: &Path) -> String {
    let unit = |message: &serde_json::Value, id: &str| {
        serde_json::json!({
            "fire": true,
            "unit": {"id": id, "key": format!("bot:{id}"), "fields": {"message": message}},
        })
    };
    let replying = unit(
        &serde_json::json!({
            "text": "re: ship it — 了解",
            "chat": {"id": 77, "title": "ops — 運用"},
            "reply_to_message": {
                "text": "ship it?",
                "chat": {"id": 77, "title": null},
                "reply_to_message": null,
            },
        }),
        "1",
    );
    let alone = unit(
        &serde_json::json!({
            "text": null,
            "chat": {"id": 78, "title": "dm"},
            "reply_to_message": null,
        }),
        "2",
    );
    let sent = serde_json::json!({"ok": true, "value": {
        "text": "Pick one — 選んで",
        "chat": {"id": 78, "title": "dm"},
        "reply_to_message": null,
    }});
    let photos = serde_json::json!({"ok": true, "value": [
        [{"file_id": "p-1 — 写真"}, {"file_id": "p-2"}],
        [{"file_id": "p-3"}],
    ]});
    let bad = serde_json::json!({"ok": true, "value": {
        "text": "garbled",
        "chat": {"id": "seven", "title": null},
        "reply_to_message": null,
    }});
    format!(
        r#"#!/bin/sh
dir='{dir}'
reply() {{ printf '%s\n' "$1"; }}
while IFS= read -r request; do
  printf '%s\n' "$request" >> "$dir/calls.jsonl"
  printf 'bot read %s\n' "$request" >&2
  call=$(printf '%s\n' "$request" | sed -n 's/^{{"call":"\([a-z_]*\)".*/\1/p')
  case "$call" in
    poll)
      if [ ! -e "$dir/polled1" ]; then : > "$dir/polled1"; reply '{replying}'
      elif [ ! -e "$dir/polled2" ]; then : > "$dir/polled2"; reply '{alone}'
      else reply '{{"fire":false}}'; fi ;;
    call)
      case "$request" in
        *'"action":"send"'*) reply '{sent}' ;;
        *'"action":"photos"'*) reply '{photos}' ;;
        *'"action":"bad"'*) reply '{bad}' ;;
        *'"action":"whoami"'*)
          token=$(printf '%s\n' "$request" | sed -n 's/.*"token":"\([^"]*\)".*/\1/p')
          printf '{{"ok":false,"error":"refused %s"}}\n' "$token" ;;
        *) reply '{{"ok":true}}' ;;
      esac ;;
    hello) reply '{{"ok":true,"proto":2}}' ;;
    *) reply '{{"ok":true}}' ;;
  esac
done
"#,
        dir = home.display(),
    )
}

/// The config over `@test/bot`: `relay`, a service of its kind that keeps its runs and prints
/// each update, then the message it replies to, read as a local checked first, or that there is
/// none; for the one with none it sends a keyboard, prints each photo, reads the answer to `bad`
/// as the call's `Err`, builds a workspace around [`BOT_TOKEN`], prints its nested token and
/// `whoami`'s refusal of it, which quotes it, and last the `Err` of `bad`, whose malformed
/// reply latches its trigger child's wire.
fn bot_config() -> String {
    r#"import "afkd"; import "std:env"; import "std:int"

import "@test/bot"

relay :: service(bot) {
  every        100ms
  keep_runs    Always
  max_attempts 1

  on_run proc(run: afkd.Run, update: bot.Update) {
    chat := update.message.chat
    $ echo update #{int.to_str(chat.id)} #{update.message.text ?? "none"}
    reply := update.message.reply_to_message
    if reply != nil {
      $ echo reply #{reply.text ?? "none"} #{int.to_str(reply.chat.id)}
    } else {
      $ echo no reply
      sent := ok(bot.send(chat, [ [ bot.Button{ text: "はい — Yes" }, bot.Button{ text: "No" } ], [ bot.Button{ text: "Later" } ] ])) ?? fail("not sent")
      $ echo sent #{sent.chat.title ?? "untitled"} #{sent.text ?? "none"}
      photos := ok(bot.photos(chat)) ?? fail("no photos")
      for row in photos {
        for photo in row {
          $ echo photo #{photo.file_id}
        }
      }
      account := bot.Account{ login: "ops — 運用", token: env.get("BOT_TOKEN") ?? fail("BOT_TOKEN is unset") }
      space := bot.Workspace{ name: "ws", owner: account }
      $ echo owner #{space.owner.token}
      match bot.whoami(space) {
        Ok() => fail("whoami was not refused")
        Err(e) => {
          $ echo whoami #{e.message}
        }
      }
      match bot.bad(chat) {
        Ok(_m) => fail("a malformed message was accepted")
        Err(e) => {
          $ echo bad #{e.message}
        }
      }
    }
  }
}
"#
    .to_owned()
}

#[test]
fn a_struct_nests_in_a_handle_and_a_value_and_a_nested_secret_is_never_printed() {
    // A handle's field is a struct that holds a struct and the one it replies to (reference
    // §13.3): two units, with and without a reply, are read down their fields, the reply as a
    // local checked first. A keyboard of lists of lists is sent as an array of arrays, a list
    // of lists is answered, a message whose `chat.id` is a string is the call's `Err` naming
    // the path and not the value, and a token two structs deep in an argument is `***` on
    // every surface afkd writes, though the plugin echoes it to its stderr and refuses
    // quoting it.
    let home = tempfile::TempDir::new().expect("tempdir");
    let dir = home.path();
    std::fs::create_dir_all(config_dir(dir)).expect("mk the config dir");
    std::fs::write(daemon_afk(dir), bot_config()).expect("write config");
    let plugin = plugins_root(dir).join("@test").join("bot");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), BOT_MANIFEST).expect("write the manifest");
    write_executable(&plugin.join("afkd-bot"), bot_exec(dir));
    let env = [("BOT_TOKEN", BOT_TOKEN)];
    let out = run_subcommand_args_with_env(dir, &["validate"], &env);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the config loads:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let daemon = spawn_headless_with_env(dir, &[], &env);
    let read_all = |paths: Vec<std::path::PathBuf>| -> String {
        paths
            .iter()
            .map(|path| std::fs::read_to_string(path).unwrap_or_default())
            .collect()
    };
    let done = || read_all(run_logs(dir, "relay")).contains("[echo] bad ");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    if !done() {
        signal_child(&daemon, libc::SIGINT);
        let out = wait_or_kill(daemon, Duration::from_secs(10));
        panic!(
            "the run never reached the malformed message; log=\n{}\nstderr=\n{}",
            std::fs::read_to_string(daemon_log(dir)).unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let runs = run_subcommand_args_with_env(dir, &["runs", "relay"], &[]);
    let runs = String::from_utf8_lossy(&runs.stdout).into_owned();
    let afk_trace: String = runs
        .lines()
        .filter(|line| line.split_whitespace().next() == Some("relay"))
        .filter_map(|line| line.split_whitespace().nth(1))
        .map(|id| {
            let out = run_subcommand_args_with_env(dir, &["trace", &format!("relay/{id}")], &[]);
            String::from_utf8_lossy(&out.stdout).into_owned()
        })
        .collect();
    signal_child(&daemon, libc::SIGINT);
    let console = wait_or_kill(daemon, Duration::from_secs(10));
    let console = format!(
        "{}{}",
        String::from_utf8_lossy(&console.stdout),
        String::from_utf8_lossy(&console.stderr)
    );
    let transcript = std::fs::read_to_string(daemon_log(dir)).unwrap_or_default();
    let log = read_all(run_logs(dir, "relay"));
    let traces = read_all(run_traces(dir, "relay"));

    // Both units were read, the reply down its own fields and the other as having none.
    for line in [
        "[echo] update 77 re: ship it — 了解",
        "[echo] reply ship it? 77",
        "[echo] update 78 none",
        "[echo] no reply",
        "[echo] sent dm Pick one — 選んで",
        "[echo] photo p-1 — 写真",
        "[echo] photo p-2",
        "[echo] photo p-3",
    ] {
        assert!(log.contains(line), "{line} is missing from run.log=\n{log}");
    }
    // The malformed message is the call's `Err`, naming where it is wrong and not its value.
    let bad = log
        .lines()
        .find(|line| line.contains("[echo] bad "))
        .unwrap_or_else(|| panic!("the call's Err is printed:\n{log}"));
    assert!(bad.contains("`value.chat.id`"), "{bad}");
    assert!(!bad.contains("seven"), "{bad}");

    // The keyboard crossed as an array of arrays, the chat as the object it was handed.
    let sent: Vec<serde_json::Value> = std::fs::read_to_string(dir.join("calls.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("each logged request is one JSON line"))
        .filter(|request: &serde_json::Value| request["action"] == "send")
        .collect();
    assert_eq!(sent.len(), 1, "one send was asked: {sent:?}");
    assert_eq!(
        sent[0]["args"],
        serde_json::json!({
            "chat": {"id": 78, "title": "dm"},
            "keyboard": [[{"text": "はい — Yes"}, {"text": "No"}], [{"text": "Later"}]],
        })
    );

    // The token, two structs deep, shows nowhere, in any part of it, and the mask stands in
    // its place: the refusal, the echo's node and the plugin's own stderr.
    let surfaces = [
        ("the daemon log", &transcript),
        ("the console", &console),
        ("run.log", &log),
        ("trace.jsonl", &traces),
        ("afk runs", &runs),
        ("afk trace", &afk_trace),
    ];
    for (surface, text) in surfaces {
        for part in ["btok-nested", "0123456789"] {
            assert!(!text.contains(part), "{surface} shows {part}:\n{text}");
        }
    }
    assert!(
        log.contains("[echo] whoami refused ***"),
        "the refusal in run.log:\n{log}"
    );
    assert!(
        log.contains("\"token\":\"***\""),
        "the plugin's stderr:\n{log}"
    );
    assert!(
        traces.contains("echo owner '***'") && afk_trace.contains("***"),
        "the echo's node:\n{traces}\n{afk_trace}"
    );
}
