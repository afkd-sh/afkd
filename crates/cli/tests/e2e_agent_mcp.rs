//! End-to-end tests for an agent's `allow` bounding its MCP tools (reference §7.2), through
//! the real binary.
//!
//! A fake `claude` leads the child's `PATH`. Given the prompt `record NAME`, it writes its
//! argv to `NAME.args` as one `[word]` cell per argument and the value of its `--mcp-config`
//! to `NAME.config`, then asks the tool server that config names for its tools, through the
//! bridge the real CLI would start, `afkd tool-proxy`, and writes the answers to `NAME.log`.
//!
//! The work dir's `.mcp.json` sets up two servers, `tracker` and `jira_cloud`, as an MCP
//! client reads them. Every agent has a proc in `tools=` and runs under a mode a test gives:
//! `Bypass_Permissions`, where `allow` is all that bounds what it may call and a tool's full
//! name would give its whole server, so one is refused at load, or `Dont_Ask`, where a full
//! name bounds that one tool.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value as Json;
use tempfile::TempDir;

use crate::common::*;

/// A bounded budget for the run, so a wedged one fails the test rather than hanging it.
const BUDGET: Duration = Duration::from_secs(30);

/// The fake `claude` the module doc describes.
const STUB: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "afkd-stub-claude 0.0.0"; exit 0; fi
config=''; prev=''; prompt=''
for a in "$@"; do
  if [ "$prev" = "--mcp-config" ]; then config="$a"; fi
  prev="$a"; prompt="$a"
done
case "$prompt" in
  'record '*)
    name=${prompt#record }
    line=''
    for a in "$@"; do line="$line[$a]"; done
    printf '%s\n' "$line" > "$name.args"
    printf '%s\n' "$config" > "$name.config"
    command=$(printf '%s' "$config" | sed -n 's/.*"command":"\([^"]*\)".*/\1/p')
    socket=$(printf '%s' "$config" | sed -n 's/.*"args":\["tool-proxy","\([^"]*\)"\].*/\1/p')
    {
      printf '%s\n' '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"stub","version":"0"}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}'
      printf '%s\n' '{"jsonrpc":"2.0","id":"list","method":"tools/list"}'
    } | "$command" tool-proxy "$socket" > "$name.log"
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":1}'
    ;;
  *)
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":1}'
    ;;
esac
"#;

/// The servers the work dir sets up: neither starts a process, so a stub that never starts
/// them is all a test needs.
const MCP_JSON: &str = r#"{
  "mcpServers": {
    "tracker": {"type": "http", "url": "https://mcp.example/tracker — 日本"},
    "jira_cloud": {"type": "http", "url": "https://mcp.example/jira"}
  }
}"#;

/// A permission mode: the word a script writes and the word it lowers to on claude's command
/// line.
#[derive(Clone, Copy)]
struct Mode {
    afk: &'static str,
    cli: &'static str,
}

/// The mode where claude ignores `--allowed-tools`.
const BYPASS: Mode = Mode {
    afk: "Bypass_Permissions",
    cli: "bypassPermissions",
};

/// A mode that refuses a call `allow` does not give.
const DONT_ASK: Mode = Mode {
    afk: "Dont_Ask",
    cli: "dontAsk",
};

/// The proc the agent is served.
const PROCS: &str = r#"
/// Says whose tools these are.
///
/// Returns whose.
whoami :: proc() -> str {
  "mine — 私"
}
"#;

/// Where a run happens: a temp `HOME` with no `.claude.json`, the fake CLI's dir, and a work
/// dir holding the `.mcp.json`.
struct Place {
    home: TempDir,
    stubs: TempDir,
    work: PathBuf,
}

impl Place {
    fn new() -> Self {
        let home = TempDir::new().expect("a temp HOME");
        std::fs::create_dir(home.path().join("tmp")).expect("mk TMPDIR");
        let stubs = TempDir::new().expect("a dir for the fake CLI");
        write_executable(&stubs.path().join("claude"), STUB);
        let work = home.path().join("作業 ✓");
        std::fs::create_dir(&work).expect("mk the work dir");
        let work = work.canonicalize().expect("the work dir's real path");
        std::fs::write(work.join(".mcp.json"), MCP_JSON).expect("write .mcp.json");
        Self { home, stubs, work }
    }

    /// Runs a script whose one agent, `name`, has `settings` beside its `tools=`, under
    /// mode `mode`, to its end, within the budget.
    fn run(&self, name: &str, settings: &str, mode: Mode) -> Output {
        let mode = mode.afk;
        let source = format!(
            "import \"afkd\"; import \"ai:claude\"; import \"std:io\"\n{PROCS}\n\
             main :: proc() {{\n  worker := claude.agent[str](\n    {settings}\n    \
             permission_mode={mode},\n    timeout=1m,\n    tools=[ whoami ],\n  )\n  \
             jailed unconfined {{\n  match ask worker(\"record {name}\") {{\n    Ok(v) => io.println(\"agent said #{{v}}\")\n    \
             Err(e) => fail(e.message)\n  }}\n  }}\n}}\n"
        );
        let script = self.work.join(format!("{name}.afk"));
        std::fs::write(&script, source).expect("write the script");
        let host = std::env::var("PATH").unwrap_or_default();
        let mut cmd = Command::new(bin_path());
        clear_layout_env(&mut cmd)
            .current_dir(&self.work)
            .env("HOME", self.home.path())
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("TMPDIR", self.home.path().join("tmp"))
            .env("PATH", format!("{}:{host}", self.stubs.path().display()))
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn afkd FILE");
        let deadline = Instant::now() + BUDGET;
        while child.try_wait().expect("poll the child").is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().expect("collect the output")
    }

    /// The fake agent's argv for `record NAME`, a `[word]` cell each.
    fn argv(&self, name: &str) -> String {
        std::fs::read_to_string(self.work.join(format!("{name}.args"))).expect("the argv")
    }

    /// The names of the servers in the `--mcp-config` the fake agent got.
    fn servers(&self, name: &str) -> Vec<String> {
        let text =
            std::fs::read_to_string(self.work.join(format!("{name}.config"))).expect("the config");
        let config: Json = serde_json::from_str(text.trim()).expect("the config is JSON");
        config["mcpServers"]
            .as_object()
            .expect("a map of servers")
            .keys()
            .cloned()
            .collect()
    }

    /// The names of the tools the procs' server listed for the fake agent.
    fn served_tools(&self, name: &str) -> Vec<String> {
        let text =
            std::fs::read_to_string(self.work.join(format!("{name}.log"))).expect("the answers");
        text.lines()
            .map(|line| serde_json::from_str::<Json>(line).expect("each answer is JSON"))
            .find(|answer| answer["id"] == "list")
            .expect("an answer to tools/list")["result"]["tools"]
            .as_array()
            .expect("a list of tools")
            .iter()
            .map(|tool| tool["name"].as_str().expect("a name").to_owned())
            .collect()
    }

    /// Asserts the run ended well, the procs are served and allowed, and the mode is `mode`.
    #[track_caller]
    fn assert_served(&self, name: &str, out: &Output, mode: Mode) {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{name}: stdout=\n{stdout}\nstderr=\n{stderr}"
        );
        assert!(stdout.contains("agent said done"), "{name}: {stdout}");
        assert_eq!(
            self.served_tools(name),
            ["whoami"],
            "{name}: the procs are served"
        );
        let argv = self.argv(name);
        assert!(
            argv.contains("[mcp__afkd]"),
            "{name}: the procs are allowed: {argv}"
        );
        assert!(
            argv.contains(&format!("[--permission-mode][{}]", mode.cli)),
            "{name}: {argv}"
        );
    }
}

/// Whether `argv` limits claude to the servers it is handed.
fn strict(argv: &str) -> bool {
    argv.contains("[--strict-mcp-config]")
}

#[test]
fn an_allow_without_an_mcp_item_starts_no_mcp_server() {
    let place = Place::new();
    let out = place.run("plain", r#"allow=[ "Read", "Edit" ],"#, BYPASS);
    place.assert_served("plain", &out, BYPASS);
    let argv = place.argv("plain");
    assert!(strict(&argv), "{argv}");
    assert_eq!(
        place.servers("plain"),
        ["afkd"],
        "tracker and jira_cloud are not handed to claude: {argv}"
    );
    assert!(
        argv.contains("[--tools][Read][Edit][--allowed-tools][Read][Edit][mcp__afkd]"),
        "{argv}"
    );
}

#[test]
fn a_wildcard_hands_claude_its_server_and_no_other() {
    let place = Place::new();
    let out = place.run(
        "named",
        r#"allow=[ "Read", "Edit", "mcp__tracker__*" ],"#,
        BYPASS,
    );
    place.assert_served("named", &out, BYPASS);
    let argv = place.argv("named");
    assert!(strict(&argv), "{argv}");
    assert_eq!(place.servers("named"), ["afkd", "tracker"], "{argv}");
    assert!(
        argv.contains(
            "[--tools][Read][Edit][--allowed-tools][Read][Edit][mcp__tracker__*][mcp__afkd]"
        ),
        "an MCP item is allowed, never loaded as a built-in tool: {argv}"
    );
}

#[test]
fn a_tool_s_full_name_hands_claude_its_server_under_a_mode_that_refuses() {
    // For a server whose name holds an underscore: the one tool is allowed, no built-in tool
    // is, and the server is handed to claude.
    let place = Place::new();
    let out = place.run(
        "full",
        r#"allow=[ "mcp__jira_cloud__create_issue" ],"#,
        DONT_ASK,
    );
    place.assert_served("full", &out, DONT_ASK);
    let argv = place.argv("full");
    assert!(strict(&argv), "{argv}");
    assert_eq!(place.servers("full"), ["afkd", "jira_cloud"], "{argv}");
    assert!(
        argv.contains("[--tools][][--allowed-tools][mcp__jira_cloud__create_issue][mcp__afkd]"),
        "{argv}"
    );
}

#[test]
fn a_tool_s_full_name_under_bypass_permissions_is_refused_at_load() {
    // claude ignores `--allowed-tools` there, so the full name would give the whole server.
    let place = Place::new();
    let out = place.run(
        "bypassed",
        r#"allow=[ "mcp__jira_cloud__create_issue" ],"#,
        BYPASS,
    );
    assert_ne!(out.status.code(), Some(0), "the load fails");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        said.contains("gives every tool of its server"),
        "the output says why: {said}"
    );
    assert!(
        said.contains("\"mcp__jira_cloud__*\""),
        "the output gives the wildcard: {said}"
    );
    assert!(
        !place.work.join("bypassed.args").exists(),
        "claude was never started"
    );
}

#[test]
fn no_allow_leaves_every_server_to_claude() {
    let place = Place::new();
    let out = place.run("open", "", BYPASS);
    place.assert_served("open", &out, BYPASS);
    let argv = place.argv("open");
    assert!(!strict(&argv), "{argv}");
    assert!(!argv.contains("[--tools]"), "{argv}");
    assert_eq!(
        place.servers("open"),
        ["afkd"],
        "only the procs' server rides inline: claude finds the others itself"
    );
}

#[test]
fn an_allow_naming_a_server_nothing_sets_up_fails_the_call() {
    let place = Place::new();
    let out = place.run("unknown", r#"allow=[ "Read", "mcp__jira__*" ],"#, BYPASS);
    assert_ne!(out.status.code(), Some(0), "the call fails");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(said.contains("jira"), "the output names the server: {said}");
    assert!(
        !place.work.join("unknown.args").exists(),
        "claude was never started"
    );
}
