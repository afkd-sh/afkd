//! End-to-end `session Per_Item` across runs (ADR-0067), through the real binary: a
//! service that cuts a fresh `git.worktree` every run calls its claude agent from another
//! directory each time, and an item that comes back still resumes its conversation.
//!
//! The plugin, `@test/kanban`, hands over three units one at a time, each only once the
//! previous one's `finish` has arrived: `k1` and `k2` on the card `card-A`, then `k3` on
//! `card-B`. A fake `claude` leads the child's `PATH` and keeps its conversations per
//! directory, as the real CLI does, so a `--resume` from a directory it never ran in misses.
//! The test reads back each launch beside the physical directory it ran in: `k2` resumes the
//! conversation `k1` minted from a worktree of its own, with no miss, and `k3` starts cold.

use std::path::Path;
use std::time::{Duration, Instant};

use crate::common::*;

/// `@test/kanban`'s proto 2 manifest: the handle type `Card` and a claiming main trigger
/// kind `card` whose `on_run` is passed one.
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
"#;

/// The units the plugin hands over, in order: two on one card, then one on another.
const UNITS: [&str; 3] = [
    r#"{"fire":true,"unit":{"id":"k1","key":"kanban:k1","thread":"card-A"}}"#,
    r#"{"fire":true,"unit":{"id":"k2","key":"kanban:k2","thread":"card-A"}}"#,
    r#"{"fire":true,"unit":{"id":"k3","key":"kanban:k3","thread":"card-B"}}"#,
];

/// The plugin's executable. A `poll` hands over the next of [`UNITS`] once as many units
/// have finished as were handed over, and is idle otherwise; a `finish` counts into
/// `finished`; `hello` greets in proto 2, and everything else is ok.
fn exec(home: &Path) -> String {
    format!(
        r#"#!/bin/sh
dir='{dir}'
reply() {{ printf '%s\n' "$1"; }}
while IFS= read -r request; do
  call=$(printf '%s\n' "$request" | sed -n 's/^{{"call":"\([a-z_]*\)".*/\1/p')
  case "$call" in
    poll)
      handed=$(cat "$dir/handed" 2>/dev/null || echo 0)
      finished=$(cat "$dir/finished" 2>/dev/null || echo 0)
      if [ "$handed" -lt 3 ] && [ "$handed" -eq "$finished" ]; then
        echo $((handed + 1)) > "$dir/handed"
        case "$handed" in
          0) reply '{k1}' ;;
          1) reply '{k2}' ;;
          *) reply '{k3}' ;;
        esac
      else
        reply '{{"fire":false}}'
      fi ;;
    finish)
      finished=$(cat "$dir/finished" 2>/dev/null || echo 0)
      echo $((finished + 1)) > "$dir/finished"
      reply '{{"ok":true}}' ;;
    hello) reply '{{"ok":true,"proto":2}}' ;;
    *) reply '{{"ok":true}}' ;;
  esac
done
"#,
        dir = home.display(),
        k1 = UNITS[0],
        k2 = UNITS[1],
        k3 = UNITS[2],
    )
}

/// The config: `develop`, a service of the plugin's kind over `repo`, calls a `session
/// Per_Item` claude agent from a fresh worktree on every run.
fn config(repo: &Path) -> String {
    format!(
        r#"import "afkd"; import "std:git"; import "ai:claude"

import "@test/kanban"

coder :: agent(claude) {{
  model   "sonnet"
  session Per_Item
  timeout 5m
}}

develop :: service(kanban) {{
  board        "https://kanban.example/b/42/看板"
  every        100ms
  max_attempts 1
  work_dir     "{repo}"
  jail         unconfined

  on_run proc(run: afkd.Run, card: kanban.Card) {{
    with git.worktree("HEAD") {{
      match ask coder("carry on with the card — 続けて ✓") {{ Ok(_) => {{ }}; Err(e) => fail(e.message) }}
    }}
  }}
}}
"#,
        repo = repo.display(),
    )
}

/// A fake `claude` that answers `--version` for the readiness probe, then logs each launch
/// to `log` as `<physical working directory>\t<argv>`. It keeps its conversations under
/// `<config>/projects/<the directory, each other byte as ->/`: a `--session-id` writes
/// `<id>.jsonl` there, and a `--resume` finds it there or logs `<directory>\tmiss` and misses
/// with the CLI's own marker. The rule matches claude's on an ASCII path only.
fn claude_stub(dir: &Path, log: &Path) {
    let envelope = r#"{"type":"result","subtype":"success","is_error":false,"result":"one line","num_turns":1}"#;
    write_executable(
        &dir.join("claude"),
        format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "afkd-stub-claude 0.0.0"; exit 0; fi
here=$(pwd -P)
printf '%s\t%s\n' "$here" "$*" >> '{log}'
dir="${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}/projects/$(printf '%s' "$here" | tr -c 'A-Za-z0-9' '-')"
prev=''
for a in "$@"; do
  [ "$a" = -- ] && break
  case "$prev" in
    --resume)
      [ -f "$dir/$a.jsonl" ] || {{
        printf '%s\tmiss\n' "$here" >> '{log}'
        echo "No conversation found with session ID: $a" >&2; exit 1
      }} ;;
    --session-id) mkdir -p "$dir" && printf '{{}}\n' > "$dir/$a.jsonl" ;;
  esac
  prev="$a"
done
printf '%s\n' '{envelope}'
"#,
            log = log.display(),
        ),
    );
}

/// The value after flag `flag` in the argv line `line`.
fn value_after<'a>(line: &'a str, flag: &str) -> Option<&'a str> {
    let mut words = line.split(' ');
    words.find(|word| *word == flag)?;
    words.next()
}

/// The folder the stub, and claude, keep `dir`'s conversations in.
fn folder(dir: &str) -> String {
    dir.replace(|c: char| !c.is_ascii_alphanumeric(), "-")
}

/// One logged line: the directory, then `--resume`, `--session-id` or `miss`, then the id
/// the flag names.
type Launch = (String, String, String);

/// Every line the stub logged, in order.
fn launches(log: &Path) -> Vec<Launch> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let (dir, argv) = line.split_once('\t').expect("<dir>\\t<argv>");
            let (flag, id) = if argv == "miss" {
                ("miss", "")
            } else {
                ["--resume", "--session-id"]
                    .into_iter()
                    .find_map(|flag| value_after(argv, flag).map(|id| (flag, id)))
                    .unwrap_or(("", ""))
            };
            (dir.to_owned(), flag.to_owned(), id.to_owned())
        })
        .collect()
}

#[test]
fn an_items_conversation_resumes_from_its_next_runs_worktree() {
    if !git_available() {
        eprintln!("SKIP e2e_session_follows_item: `git` not found on PATH.");
        return;
    }
    let home = tempfile::TempDir::new().expect("tempdir");
    let dir = home.path();
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).expect("mk the repo");
    git_init_repo(&repo);
    std::fs::create_dir_all(config_dir(dir)).expect("mk the config dir");
    std::fs::write(daemon_afk(dir), config(&repo)).expect("write config");
    let plugin = plugins_root(dir).join("@test").join("kanban");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), MANIFEST).expect("write the manifest");
    write_executable(&plugin.join("afkd-kanban"), exec(dir));
    let stubs = tempfile::TempDir::new().expect("tempdir for the fake claude");
    let log = dir.join("claude.log");
    claude_stub(stubs.path(), &log);

    let out = run_subcommand_args(dir, &["validate"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the config loads:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let host_path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{host_path}", stubs.path().display());
    let daemon = spawn_headless_with_env(dir, &[], &[("PATH", &path)]);
    let finished = || {
        std::fs::read_to_string(dir.join("finished"))
            .ok()
            .and_then(|n| n.trim().parse::<usize>().ok())
            .unwrap_or(0)
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while finished() < UNITS.len() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(10));
    let said = String::from_utf8_lossy(&out.stderr);
    let logged = launches(&log);
    assert_eq!(
        finished(),
        UNITS.len(),
        "not every unit finished; stderr=\n{said}\nlaunches={logged:#?}"
    );
    assert_eq!(logged.len(), 7, "{logged:#?}");
    let flags: Vec<&str> = logged.iter().map(|(_, flag, _)| flag.as_str()).collect();
    assert_eq!(
        flags,
        [
            // k1: no conversation yet, so a miss and a mint.
            "--resume",
            "miss",
            "--session-id",
            // k2: one launch, which resumes.
            "--resume",
            // k3: another card, so a miss and a mint.
            "--resume",
            "miss",
            "--session-id",
        ],
        "{logged:#?}"
    );
    let (k1, k2, k3) = (&logged[0..3], &logged[3], &logged[4..7]);

    // k1 resumes, misses and mints one id, all in its worktree.
    let minted = &k1[2].2;
    assert_eq!(&k1[0].2, minted, "{logged:#?}");
    assert!(k1.iter().all(|(d, _, _)| d == &k1[0].0), "{logged:#?}");

    // k2 runs from another worktree and resumes k1's conversation there.
    assert_ne!(k2.0, k1[0].0, "each run cuts its own worktree: {logged:#?}");
    assert_eq!(&k2.2, minted, "{logged:#?}");
    let projects = dir.join(".claude/projects");
    let file = format!("{minted}.jsonl");
    assert!(
        projects.join(folder(&k2.0)).join(&file).is_file(),
        "the conversation moved under k2's worktree: {logged:#?}"
    );
    assert!(
        !projects.join(folder(&k1[0].0)).join(&file).exists(),
        "and left k1's: {logged:#?}"
    );

    // k3, another card, has no conversation, so it starts cold under an id of its own.
    let fresh = &k3[2].2;
    assert_ne!(fresh, minted, "{logged:#?}");
    assert_eq!(&k3[0].2, fresh, "{logged:#?}");
    assert_ne!(k3[0].0, k2.0, "{logged:#?}");
}
