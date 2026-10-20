//! End-to-end plugin actions from any slot (lang-v2 §16.3): the real `afkd` binary on a v2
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
//! The plugin declares a `[config]`, and its settings file `plugins/@test/kanban.afkd` sets
//! it (lang-v2 §16.4): each per-call child is sent the file's settings, typed, in its
//! request, and the trigger child none, its `hello` carrying its service's own. A reload
//! that changes the file reaches the next call.

mod common;

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use common::*;

/// `@test/kanban`'s proto 2 manifest: the handle type `Card`, a claiming main trigger kind
/// `card` whose `on_run` is passed one, one action, `note`, taking a string, a positional
/// string `by` defaulted to [`BY_DEFAULT`], and a named-only `list[string]` defaulted to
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
  name = "by"
  type = "string"
  default = "afkd-bot — 自分 ✓"

  [[action.param]]
  name = "labels"
  type = "list[string]"
  named_only = true
  default = []

[config]

[[config.setting]]
name = "token"
type = "string"
required = true

[[config.setting]]
name = "boards"
type = "list[string]"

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

/// `plugins/@test/kanban.afkd` with `token` and `refresh` as given, under a comment, with
/// two boards, one of them wide glyphs. `retries` is left to its default.
fn settings_file(token: &str, refresh: &str) -> String {
    let token = token.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "// ~/.config/afkd/plugins/@test/kanban.afkd — 看板\n\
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
        r#"import "core"; import "core:fs"; import "core:interval"

import "@test/kanban"

ping :: proc() {{
  kanban.note("from a proc — プロック ✓", labels=["proc"])
}}

digest :: service(interval) {{
  every    200ms
  work_dir "{work}"
  env      {{ KANBAN_PROBE: "{PROBE}" }}

  on_run(run: core.Run) {{
    if fs.is_file("{sentinel}") {{ return }}
    $ touch '{sentinel}'
    kanban.note("from on_run — #{{run.id}}", labels=["on_run"])
    ping()
  }}
}}

develop :: service(kanban) {{
  board         "https://kanban.example/b/42/看板"
  poll_interval 100ms
  max_attempts  1

  on_run(run: core.Run, card: kanban.Card) {{
    kanban.note("from the trigger — #{{card.key}}", labels=["trigger"])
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
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::TempDir::new().expect("tempdir");
    std::fs::create_dir_all(config_dir(home.path())).expect("mk the config dir");
    std::fs::create_dir_all(work_dir(home.path())).expect("mk the work dir");
    std::fs::write(daemon_afkd(home.path()), config(home.path())).expect("write config");
    write_settings(home.path(), &settings_file(TOKEN, "1m"));
    let plugin = plugins_root(home.path()).join("@test").join("kanban");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), MANIFEST).expect("write the manifest");
    let exec_path = plugin.join("afkd-kanban");
    std::fs::write(&exec_path, exec(home.path())).expect("write the plugin");
    std::fs::set_permissions(&exec_path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    home
}

/// Write `body` as the plugin's settings file.
fn write_settings(home: &Path, body: &str) {
    let path = plugins_root(home).join("@test").join("kanban.afkd");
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
            .to_string()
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

/// A config whose one service, an interval, calls `note` on every run.
fn ticking(_home: &Path) -> String {
    r#"import "core"; import "core:interval"

import "@test/kanban"

tick :: service(interval) {
  every 200ms

  on_run(run: core.Run) {
    kanban.note("tick — #{run.id}", labels=["tick"])
  }
}
"#
    .to_string()
}

/// Wait until the plugin has logged a `call` whose settings carry `token`, up to `budget`,
/// returning every request it logged.
fn wait_for_token(home: &Path, token: &str, budget: Duration) -> Vec<serde_json::Value> {
    let deadline = Instant::now() + budget;
    loop {
        let logged = recorded(home);
        if logged
            .iter()
            .any(|l| l["request"]["settings"]["token"] == token)
            || Instant::now() >= deadline
        {
            return logged;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Poll the daemon log until it holds at least `want` occurrences of `needle`, up to
/// `budget`, returning what it holds. Counting, because every applied reload narrates the
/// same summary, so the second's barrier must not be satisfied by the first.
fn wait_for_daemon_log_count(home: &Path, needle: &str, want: usize, budget: Duration) -> String {
    let deadline = Instant::now() + budget;
    loop {
        let log = std::fs::read_to_string(daemon_log(home)).unwrap_or_default();
        if log.matches(needle).count() >= want || Instant::now() >= deadline {
            return log;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_reload_moves_a_providers_settings_to_the_next_call() {
    let home = home_with(ticking);
    let dir = home.path();
    let changed = "provider `@test/kanban` settings changed (its next call reads them)";

    let daemon = spawn_headless_streaming(dir, &[]);
    let logged = wait_for_token(dir, TOKEN, Duration::from_secs(20));
    assert!(
        logged
            .iter()
            .any(|l| l["request"]["settings"] == sent_settings(TOKEN)),
        "no call carried the file's settings: {logged:#?}"
    );

    // A comment and `1m` respelled `60s`: the same settings, so no row. The barrier is the
    // reload summary, so the row's absence is read after the reload finished.
    write_settings(
        dir,
        &format!(
            "// respelled, the same value\n{}",
            settings_file(TOKEN, "60s")
        ),
    );
    daemon.signal(libc::SIGHUP);
    let log = wait_for_daemon_log_count(dir, "reload: Config reloaded", 1, Duration::from_secs(20));
    assert!(
        log.contains("reload: Config reloaded"),
        "the daemon never finished the first reload:\n{log}"
    );
    assert!(
        !log.contains(changed),
        "a respelling changed nothing:\n{log}"
    );

    // A rotated token: the row, once, and the next call carries it.
    let rotated = "tok-2 — 新しい ✓";
    write_settings(dir, &settings_file(rotated, "60s"));
    daemon.signal(libc::SIGHUP);
    let log = wait_for_daemon_log_count(dir, "reload: Config reloaded", 2, Duration::from_secs(20));
    let logged = wait_for_token(dir, rotated, Duration::from_secs(20));
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(Duration::from_secs(20));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        log.matches(changed).count(),
        1,
        "the reload must narrate the change, once:\n{log}"
    );
    assert!(
        stderr.contains(&format!("afkd: reload: {changed}")),
        "and say it on stderr:\n{stderr}"
    );

    // One service, one run at a time, so the log is in call order: every call before the
    // reload carries the old token and every one after it the new, nothing restarted.
    let tokens: Vec<&str> = logged
        .iter()
        .filter(|l| l["request"]["call"] == "call")
        .map(|l| {
            l["request"]["settings"]["token"]
                .as_str()
                .unwrap_or_default()
        })
        .collect();
    let first_new = tokens
        .iter()
        .position(|t| *t == rotated)
        .unwrap_or_else(|| panic!("no call carried the rotated token: {tokens:?}"));
    assert!(first_new > 0, "{tokens:?}");
    assert!(
        tokens[..first_new].iter().all(|t| *t == TOKEN)
            && tokens[first_new..].iter().all(|t| *t == rotated),
        "{tokens:?}"
    );
    assert_eq!(
        logged
            .iter()
            .rev()
            .find(|l| l["request"]["call"] == "call")
            .map(|l| &l["request"]["settings"]),
        Some(&sent_settings(rotated)),
        "the rest of the file still crosses"
    );

    // With no file, the required token is a load error naming where it goes.
    std::fs::remove_file(plugins_root(dir).join("@test").join("kanban.afkd"))
        .expect("delete the settings file");
    let (out, err, code) = run(dir, &["validate"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.contains(
            "missing required setting \"token\" for plugin @test/kanban, which has no config file"
        ),
        "{out}{err}"
    );
    assert!(
        err.contains("hint: create plugins/@test/kanban.afkd and set token there"),
        "{out}{err}"
    );
}
