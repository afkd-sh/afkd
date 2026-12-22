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
//! `Bypass_Permissions`, where `allow` is all that bounds what it may call, or `Dont_Ask`,
//! where a tool's full name bounds that one tool.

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
             main :: proc() {{\n  worker := claude.agent(\n    {settings}\n    \
             permission_mode={mode},\n    timeout=1m,\n    tools=[ whoami ],\n  )\n  \
             jailed unconfined {{\n  match ask worker(\"record {name}\") {{\n    Ok(v) => io.println(\"agent said #{{v}}\")\n    \
             Err(e) => fail(e.message)\n  }}\n  }}\n}}\n"
        );
        let script = self.work.join(format!("{name}.afk"));
        std::fs::write(&script, source).expect("write the script");
        let host = std::env::var("PATH").unwrap_or_default();
        let mut cmd = Command::new(afk_path());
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
        let mut child = cmd.spawn().expect("spawn afk FILE");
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

/// What an agent's `allow` hands claude.
struct Handed {
    /// The name of the agent's run in its `Place`.
    name: &'static str,
    /// The agent's `allow` setting, or nothing.
    allow: &'static str,
    /// The mode it runs under.
    mode: Mode,
    /// The servers `--mcp-config` holds.
    servers: &'static [&'static str],
    /// The argv's cells from `[--tools]` to the end of `[--allowed-tools]` when claude is
    /// limited to those servers; `None` when it finds servers of its own.
    bounded: Option<&'static str>,
    /// Why the row holds.
    why: &'static str,
}

#[test]
fn an_agents_allow_decides_the_mcp_servers_claude_is_handed() {
    let rows = [
        Handed {
            name: "plain",
            allow: r#"allow=[ "Read", "Edit" ],"#,
            mode: BYPASS,
            servers: &["afkd"],
            bounded: Some("[--tools][Read][Edit][--allowed-tools][Read][Edit][mcp__afkd]"),
            why: "without an MCP item, tracker and jira_cloud are not handed to claude",
        },
        Handed {
            name: "named",
            allow: r#"allow=[ "Read", "Edit", "mcp__tracker__*" ],"#,
            mode: BYPASS,
            servers: &["afkd", "tracker"],
            bounded: Some(
                "[--tools][Read][Edit][--allowed-tools][Read][Edit][mcp__tracker__*][mcp__afkd]",
            ),
            why: "a wildcard hands its server and no other; an MCP item is allowed, never \
                  loaded as a built-in tool",
        },
        Handed {
            name: "full",
            allow: r#"allow=[ "mcp__jira_cloud__create_issue" ],"#,
            mode: DONT_ASK,
            servers: &["afkd", "jira_cloud"],
            bounded: Some("[--tools][][--allowed-tools][mcp__jira_cloud__create_issue][mcp__afkd]"),
            why: "a full name, of a server whose name holds an underscore: the one tool is \
                  allowed, no built-in tool is, and the server is handed to claude",
        },
        Handed {
            name: "open",
            allow: "",
            mode: BYPASS,
            servers: &["afkd"],
            bounded: None,
            why: "with no allow only the procs' server rides inline: claude finds the others \
                  itself",
        },
    ];
    let place = Place::new();
    for Handed {
        name,
        allow,
        mode,
        servers,
        bounded,
        why,
    } in rows
    {
        let out = place.run(name, allow, mode);
        place.assert_served(name, &out, mode);
        let argv = place.argv(name);
        assert_eq!(place.servers(name), servers, "{name}: {why}: {argv}");
        assert_eq!(
            argv.contains("[--strict-mcp-config]"),
            bounded.is_some(),
            "{name}: {why}: {argv}"
        );
        match bounded {
            Some(cells) => assert!(argv.contains(cells), "{name}: {why}: {argv}"),
            None => assert!(!argv.contains("[--tools]"), "{name}: {why}: {argv}"),
        }
    }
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
