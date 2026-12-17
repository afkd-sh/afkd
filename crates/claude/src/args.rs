//! Maps a validated [`ClaudeAgentConfig`] and a run's prompt and dirs onto the `claude`
//! argument vector: a pure total function, since validation already happened.

use std::collections::BTreeMap;
use std::path::Path;

use afkd_engine::mcp;
use afkd_engine::tools::ToolMount;
use afkd_lang::schema::item_tool;
use serde_json::Value;

use crate::settings::ClaudeAgentConfig;

/// Whether a session launch resumes an existing conversation or creates one under a
/// chosen id; the worker decides, and `build_args` only emits the flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionMode {
    /// Continues the conversation at `id` (`--resume <id>`), keeping the same id.
    Resume,
    /// Mints a new conversation at `id` (`--session-id <id>`), labelled `name` so it is
    /// findable in claude's `/resume` picker.
    Create,
}

/// A decided session launch: its mode, the deterministic id and the display name a new
/// session is labelled with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionArgs {
    /// Resumes an existing conversation or creates a new one.
    pub mode: SessionMode,
    /// The session id, a valid uuid.
    pub id: String,
    /// The session's display name, set with `-n` only on the create path.
    pub name: String,
}

/// How the run's prompt reaches the CLI, and with it whether the CLI can be spoken to
/// again after it starts. Exclusive: `--input-format stream-json` reads every message
/// off stdin, so a positional prompt has nowhere to go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptDelivery {
    /// The prompt is the trailing positional argument, after `--`, and the launch is a
    /// monologue. Every run without an attached inbox takes this path.
    Positional,
    /// The prompt is the first stdin message in `stream-json` framing and the pipe stays
    /// open, so further messages join the conversation at the next tool boundary; the session
    /// ends when the pipe closes. Only for a run with an inbox.
    Streamed,
}

/// Builds the `claude` argument vector for a run. There is no `--max-turns` flag, so the
/// turn bound is the result subtype plus the engine's deadline. The session flags sit
/// among the options before `--`; only a create carries the `-n` label. `schema` is the
/// JSON schema of a typed agent's reply, as `--json-schema` takes it, and `tools` the server
/// of the procs the agent may call (reference §7.6). `servers` is the MCP servers its `allow`
/// names: `None` for an agent with no `allow`, which leaves the CLI's own MCP loading as it
/// is, and `Some` for one with, which restricts the CLI to them and the procs' server.
#[expect(
    clippy::too_many_arguments,
    reason = "one argument per launch fact the worker decides"
)]
pub(crate) fn build_args(
    cfg: &ClaudeAgentConfig,
    prompt: &str,
    add_dirs: &[std::path::PathBuf],
    skill_staging_dir: Option<&Path>,
    session: Option<&SessionArgs>,
    schema: Option<&str>,
    tools: Option<&ToolMount>,
    servers: Option<&BTreeMap<String, Value>>,
    delivery: PromptDelivery,
) -> Vec<String> {
    // One JSON event per line, streamed live into the log; the CLI rejects
    // `--print --output-format stream-json` without `--verbose`.
    let mut args = vec![
        "-p".to_owned(),
        "--output-format".to_owned(),
        "stream-json".to_owned(),
        "--verbose".to_owned(),
    ];

    // The input side of the framing, only for a streamed prompt: it is what lets afkd
    // speak to a run already started.
    if delivery == PromptDelivery::Streamed {
        args.push("--input-format".to_owned());
        args.push("stream-json".to_owned());
    }

    // The staged skills plugin, its manifest already written: `--plugin-dir` loads skills
    // from a dir without writing into `.claude/`. Omitted with no skill staged.
    if let Some(dir) = skill_staging_dir {
        args.push("--plugin-dir".to_owned());
        args.push(dir.to_string_lossy().into_owned());
    }

    // The CLI accepts an open set of models, so it passes through verbatim.
    if let Some(model) = &cfg.model {
        args.push("--model".to_owned());
        args.push(model.clone());
    }
    if let Some(effort) = &cfg.effort {
        args.push("--effort".to_owned());
        args.push(effort.clone());
    }
    if let Some(mode) = &cfg.permission_mode {
        args.push("--permission-mode".to_owned());
        args.push(mode.clone());
    }

    // A typed reply: the CLI answers with `structured_output` that fits the schema.
    if let Some(schema) = schema {
        args.push("--json-schema".to_owned());
        args.push(schema.to_owned());
    }

    // The MCP servers the CLI starts. With no `allow` it loads every one it finds, and the
    // server of the agent's procs rides inline beside them. With one, `--strict-mcp-config`
    // limits it to the servers `--mcp-config` hands it: the ones `allow` names and the
    // agent's procs, so a server no item names is never started.
    if let Some(selected) = servers {
        args.push("--strict-mcp-config".to_owned());
        if tools.is_some() || !selected.is_empty() {
            args.push("--mcp-config".to_owned());
            args.push(mcp_config(selected, tools));
        }
    } else if let Some(mount) = tools {
        args.push("--mcp-config".to_owned());
        args.push(mcp_config(&BTreeMap::new(), Some(mount)));
    }

    // `allow` splits in two: each item's tool is loaded, once however many rules name it,
    // and the item runs without asking. `--tools` takes no MCP tool, so an MCP item goes
    // to `--allowed-tools` alone, its server started by `--mcp-config` above. An empty list
    // of built-in tools loads none, which the CLI spells `""`; an unset `allow` leaves every
    // tool loaded. Each flag is variadic, and an empty list omits it. The agent's procs run
    // without asking in every permission mode, whatever `allow` says; `deny` still takes
    // them.
    let served = tools.map(|_| format!("mcp__{}", mcp::SERVER));
    if let Some(allow) = &cfg.allow {
        let mut tools: Vec<String> = Vec::new();
        for tool in allow.iter().map(|item| item_tool(item)) {
            if !tool.starts_with("mcp__") && !tools.iter().any(|seen| seen == tool) {
                tools.push(tool.to_owned());
            }
        }
        if tools.is_empty() {
            tools.push(String::new());
        }
        push_list_flag(&mut args, "--tools", &tools);
        let allowed: Vec<String> = allow.iter().cloned().chain(served).collect();
        push_list_flag(&mut args, "--allowed-tools", &allowed);
    } else if let Some(served) = served {
        push_list_flag(&mut args, "--allowed-tools", &[served]);
    }
    push_list_flag(&mut args, "--disallowed-tools", &cfg.deny);

    // Among the options before `--`; only the mint carries the `-n` label.
    if let Some(session) = session {
        match session.mode {
            SessionMode::Resume => {
                args.push("--resume".to_owned());
                args.push(session.id.clone());
            }
            SessionMode::Create => {
                args.push("-n".to_owned());
                args.push(session.name.clone());
                args.push("--session-id".to_owned());
                args.push(session.id.clone());
            }
        }
    }

    // The agent-permission surface, not the sandbox bind set: it must hold on an
    // unconfined run too, so scratch rides here unconditionally.
    for dir in add_dirs {
        args.push("--add-dir".to_owned());
        args.push(dir.to_string_lossy().into_owned());
    }

    // A literal `--` ends option parsing, or the variadic `--add-dir` would swallow the
    // prompt as one more directory. Only on the positional path: under
    // `--input-format stream-json` the CLI rejects a positional prompt.
    if delivery == PromptDelivery::Positional {
        args.push("--".to_owned());
        // Verbatim, safe unescaped because no shell is involved.
        args.push(prompt.to_owned());
    }
    args
}

/// The `--mcp-config` JSON naming the `selected` servers, verbatim, and the stdio server
/// `mount` starts, under [`mcp::SERVER`], which keeps its name over a selected one of it.
fn mcp_config(selected: &BTreeMap<String, Value>, mount: Option<&ToolMount>) -> String {
    let mut servers: serde_json::Map<String, Value> = selected
        .iter()
        .map(|(name, server)| (name.clone(), server.clone()))
        .collect();
    if let Some(mount) = mount {
        servers.insert(
            mcp::SERVER.to_owned(),
            serde_json::json!({
                "type": "stdio",
                "command": mount.command.to_string_lossy(),
                "args": mount.args,
            }),
        );
    }
    serde_json::json!({ "mcpServers": servers }).to_string()
}

/// Appends a variadic `<flag> <value…>` group, or nothing when the list is empty.
fn push_list_flag(args: &mut Vec<String>, flag: &str, values: &[String]) {
    if values.is_empty() {
        return;
    }
    args.push(flag.to_owned());
    args.extend(values.iter().cloned());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).into()).collect()
    }

    /// A launch under test: its config, the MCP servers its `allow` names, and the argv it
    /// is expected to give after the fixed prefix.
    type McpCase<'a> = (
        &'a ClaudeAgentConfig,
        Option<&'a BTreeMap<String, Value>>,
        Vec<&'a str>,
    );

    #[test]
    fn build_args_per_shape() {
        // (config, granted dirs, staged plugin dir, session, delivery, the argv after
        // HEAD). Exact vectors, so each row also forbids every flag it does not list.
        type Case<'a> = (
            &'a ClaudeAgentConfig,
            &'a [&'a str],
            Option<&'a Path>,
            Option<&'a SessionArgs>,
            PromptDelivery,
            Vec<&'a str>,
        );
        // The fixed prefix every launch carries.
        const HEAD: [&str; 4] = ["-p", "--output-format", "stream-json", "--verbose"];
        let resume = SessionArgs {
            mode: SessionMode::Resume,
            id: "11111111-1111-1111-1111-111111111111".into(),
            name: "digest".into(),
        };
        let create = SessionArgs {
            mode: SessionMode::Create,
            id: "22222222-2222-2222-2222-222222222222".into(),
            name: "groom-card-42".into(),
        };
        let allowing = |allow: &[&str], deny: &[&str]| ClaudeAgentConfig {
            allow: Some(owned(allow)),
            deny: owned(deny),
            ..ClaudeAgentConfig::default()
        };
        let names = allowing(&["Read", "Grep", "Edit"], &[]);
        let rule = allowing(&["Read", "Bash(make *)"], &[]);
        let two_rules = allowing(&["Bash(git diff *)", "Read", "Bash(git log *)"], &[]);
        let denied = allowing(&["Read", "Bash"], &["Bash(glab *)", "WebFetch"]);
        let none = allowing(&[], &[]);
        let only_denied = ClaudeAgentConfig {
            deny: owned(&["Bash(rm *)"]),
            ..ClaudeAgentConfig::default()
        };
        let tuned = ClaudeAgentConfig {
            model: Some("opus".into()),
            effort: Some("high".into()),
            permission_mode: Some("acceptEdits".into()),
            ..ClaudeAgentConfig::default()
        };
        let bare = ClaudeAgentConfig::default();
        let plugin = Path::new("/scratch/run1/claude-plugin");
        let cases: Vec<Case<'_>> = vec![
            // No default floor: afkd emits no tool-permission flag and no
            // `--permission-mode` the operator did not write, so the vendor CLI's own
            // default stands and the agent's authority is the operator's to set
            // (ADR-0081 §3). A floor added here goes red on this vector.
            (
                &bare,
                &[],
                None,
                None,
                PromptDelivery::Positional,
                vec!["--", "do the thing"],
            ),
            // Each `--add-dir` takes one dir, and a `--` before the prompt keeps the
            // last one from swallowing it.
            (
                &tuned,
                &["/scratch/run1", "/skills/foo", "/skills/bar"],
                None,
                None,
                PromptDelivery::Positional,
                vec![
                    "--model",
                    "opus",
                    "--effort",
                    "high",
                    "--permission-mode",
                    "acceptEdits",
                    "--add-dir",
                    "/scratch/run1",
                    "--add-dir",
                    "/skills/foo",
                    "--add-dir",
                    "/skills/bar",
                    "--",
                    "do the thing",
                ],
            ),
            // A name is loaded and runs without asking.
            (
                &names,
                &[],
                None,
                None,
                PromptDelivery::Positional,
                vec![
                    "--tools",
                    "Read",
                    "Grep",
                    "Edit",
                    "--allowed-tools",
                    "Read",
                    "Grep",
                    "Edit",
                    "--",
                    "do the thing",
                ],
            ),
            // A rule loads its tool and runs only what it matches, verbatim.
            (
                &rule,
                &[],
                None,
                None,
                PromptDelivery::Positional,
                vec![
                    "--tools",
                    "Read",
                    "Bash",
                    "--allowed-tools",
                    "Read",
                    "Bash(make *)",
                    "--",
                    "do the thing",
                ],
            ),
            // Two rules on one tool load it once, where the first names it.
            (
                &two_rules,
                &[],
                None,
                None,
                PromptDelivery::Positional,
                vec![
                    "--tools",
                    "Bash",
                    "Read",
                    "--allowed-tools",
                    "Bash(git diff *)",
                    "Read",
                    "Bash(git log *)",
                    "--",
                    "do the thing",
                ],
            ),
            // `deny` forwards verbatim beside `allow`, its rule grammar included.
            (
                &denied,
                &[],
                None,
                None,
                PromptDelivery::Positional,
                vec![
                    "--tools",
                    "Read",
                    "Bash",
                    "--allowed-tools",
                    "Read",
                    "Bash",
                    "--disallowed-tools",
                    "Bash(glab *)",
                    "WebFetch",
                    "--",
                    "do the thing",
                ],
            ),
            // An empty `allow` loads no built-in tool, and allows nothing.
            (
                &none,
                &[],
                None,
                None,
                PromptDelivery::Positional,
                vec!["--tools", "", "--", "do the thing"],
            ),
            // No `allow` leaves every tool loaded, `deny` still refusing its part.
            (
                &only_denied,
                &[],
                None,
                None,
                PromptDelivery::Positional,
                vec!["--disallowed-tools", "Bash(rm *)", "--", "do the thing"],
            ),
            // ADR-0017 Revision §2: a staged plugin dir under scratch.
            (
                &bare,
                &[],
                Some(plugin),
                None,
                PromptDelivery::Positional,
                vec![
                    "--plugin-dir",
                    "/scratch/run1/claude-plugin",
                    "--",
                    "do the thing",
                ],
            ),
            // The name accompanies a mint only.
            (
                &bare,
                &[],
                None,
                Some(&resume),
                PromptDelivery::Positional,
                vec![
                    "--resume",
                    "11111111-1111-1111-1111-111111111111",
                    "--",
                    "do the thing",
                ],
            ),
            (
                &bare,
                &[],
                None,
                Some(&create),
                PromptDelivery::Positional,
                vec![
                    "-n",
                    "groom-card-42",
                    "--session-id",
                    "22222222-2222-2222-2222-222222222222",
                    "--",
                    "do the thing",
                ],
            ),
            // A streamed prompt arrives on stdin: no terminator, no positional.
            (
                &bare,
                &["/scratch/run1"],
                None,
                None,
                PromptDelivery::Streamed,
                vec![
                    "--input-format",
                    "stream-json",
                    "--add-dir",
                    "/scratch/run1",
                ],
            ),
        ];
        for (cfg, dirs, plugin, session, delivery, tail) in cases {
            let dirs: Vec<std::path::PathBuf> = dirs.iter().map(Into::into).collect();
            let args = build_args(
                cfg,
                "do the thing",
                &dirs,
                plugin,
                session,
                None,
                None,
                None,
                delivery,
            );
            let expected: Vec<&str> = HEAD.iter().copied().chain(tail).collect();
            assert_eq!(args, expected);
        }

        // An `allow` limits the MCP servers the CLI starts to the ones it names: `servers`
        // are those, selected from the configurations the CLI would have read. No server
        // and no procs leaves `--strict-mcp-config` alone, and the CLI starts none.
        let tracker = serde_json::json!({"type": "http", "url": "https://mcp.example/ü"});
        let tracker_config =
            r#"{"mcpServers":{"tracker":{"type":"http","url":"https://mcp.example/ü"}}}"#;
        let tracker_only = BTreeMap::from([("tracker".to_owned(), tracker)]);
        let nothing = BTreeMap::new();
        let with_mcp = allowing(&["Read", "mcp__tracker__*"], &[]);
        let only_mcp = allowing(&["mcp__tracker__create_pull_request"], &[]);
        let mcp_denied = allowing(&["Read", "mcp__tracker__*"], &["mcp__*"]);
        let mcp_cases: Vec<McpCase<'_>> = vec![
            // An `allow` with no MCP item starts no MCP server.
            (
                &names,
                Some(&nothing),
                vec![
                    "--strict-mcp-config",
                    "--tools",
                    "Read",
                    "Grep",
                    "Edit",
                    "--allowed-tools",
                    "Read",
                    "Grep",
                    "Edit",
                    "--",
                    "do the thing",
                ],
            ),
            // A wildcard item hands its server over, and is allowed, not loaded.
            (
                &with_mcp,
                Some(&tracker_only),
                vec![
                    "--strict-mcp-config",
                    "--mcp-config",
                    tracker_config,
                    "--tools",
                    "Read",
                    "--allowed-tools",
                    "Read",
                    "mcp__tracker__*",
                    "--",
                    "do the thing",
                ],
            ),
            // Only MCP items: no built-in tool is loaded.
            (
                &only_mcp,
                Some(&tracker_only),
                vec![
                    "--strict-mcp-config",
                    "--mcp-config",
                    tracker_config,
                    "--tools",
                    "",
                    "--allowed-tools",
                    "mcp__tracker__create_pull_request",
                    "--",
                    "do the thing",
                ],
            ),
            // `deny` goes as written beside it, and wins over `allow` in the CLI.
            (
                &mcp_denied,
                Some(&tracker_only),
                vec![
                    "--strict-mcp-config",
                    "--mcp-config",
                    tracker_config,
                    "--tools",
                    "Read",
                    "--allowed-tools",
                    "Read",
                    "mcp__tracker__*",
                    "--disallowed-tools",
                    "mcp__*",
                    "--",
                    "do the thing",
                ],
            ),
            // An empty `allow` is still an `allow`: no MCP server either.
            (
                &none,
                Some(&nothing),
                vec!["--strict-mcp-config", "--tools", "", "--", "do the thing"],
            ),
            // No `allow`: the CLI's own loading, as before.
            (
                &only_denied,
                None,
                vec!["--disallowed-tools", "Bash(rm *)", "--", "do the thing"],
            ),
        ];
        for (cfg, servers, tail) in mcp_cases {
            let args = build_args(
                cfg,
                "do the thing",
                &[],
                None,
                None,
                None,
                None,
                servers,
                PromptDelivery::Positional,
            );
            let expected: Vec<&str> = HEAD.iter().copied().chain(tail).collect();
            assert_eq!(args, expected);
        }
    }

    /// A typed agent's schema rides as one argument among the options, before the `--`
    /// and the prompt on a positional launch, and on a streamed one too; it is the JSON
    /// verbatim, quotes and unicode included, since no shell is involved.
    #[test]
    fn a_reply_schema_rides_among_the_options_on_both_deliveries() {
        const HEAD: [&str; 4] = ["-p", "--output-format", "stream-json", "--verbose"];
        let schema = r#"{"type":"object","properties":{"value":{"type":"string","enum":["日本","a \"b\""]}}}"#;
        let tuned = ClaudeAgentConfig {
            model: Some("sonnet".into()),
            ..ClaudeAgentConfig::default()
        };
        let dirs = vec![std::path::PathBuf::from("/scratch/run1")];
        let positional = build_args(
            &tuned,
            "find all invalid files",
            &dirs,
            None,
            None,
            Some(schema),
            None,
            None,
            PromptDelivery::Positional,
        );
        let tail = [
            "--model",
            "sonnet",
            "--json-schema",
            schema,
            "--add-dir",
            "/scratch/run1",
            "--",
            "find all invalid files",
        ];
        let expected: Vec<&str> = HEAD.iter().copied().chain(tail).collect();
        assert_eq!(positional, expected, "positional");
        let streamed = build_args(
            &tuned,
            "find all invalid files",
            &dirs,
            None,
            None,
            Some(schema),
            None,
            None,
            PromptDelivery::Streamed,
        );
        let tail = [
            "--input-format",
            "stream-json",
            "--model",
            "sonnet",
            "--json-schema",
            schema,
            "--add-dir",
            "/scratch/run1",
        ];
        let expected: Vec<&str> = HEAD.iter().copied().chain(tail).collect();
        assert_eq!(streamed, expected, "streamed");
    }

    /// The server of an agent's procs (reference §7.6) rides as one inline `--mcp-config`
    /// among the options, its path and arguments verbatim, and its tools are allowed without
    /// a prompt: alone when `allow` is unset, last in the group when it is set, and under any
    /// permission mode, `deny` still beside it.
    #[test]
    fn a_tool_server_rides_inline_with_its_tools_allowed() {
        const HEAD: [&str; 4] = ["-p", "--output-format", "stream-json", "--verbose"];
        let mount = ToolMount {
            command: "/home/åsa/.local/bin/afkd v2".into(),
            args: vec!["tool-proxy".into(), "/tmp/afkd-tools-日本/s".into()],
            dir: "/tmp/afkd-tools-日本".into(),
            read_only: vec!["/home/åsa/.local/bin/afkd v2".into()],
        };
        let config = r#"{"mcpServers":{"afkd":{"args":["tool-proxy","/tmp/afkd-tools-日本/s"],"command":"/home/åsa/.local/bin/afkd v2","type":"stdio"}}}"#;
        let planned = ClaudeAgentConfig {
            permission_mode: Some("plan".into()),
            allow: Some(owned(&["Read", "Bash(make *)"])),
            deny: owned(&["WebFetch"]),
            ..ClaudeAgentConfig::default()
        };
        let tracker = serde_json::json!({"type": "stdio", "command": "gh-mcp", "args": ["serve"]});
        let both_config = r#"{"mcpServers":{"afkd":{"args":["tool-proxy","/tmp/afkd-tools-日本/s"],"command":"/home/åsa/.local/bin/afkd v2","type":"stdio"},"tracker":{"args":["serve"],"command":"gh-mcp","type":"stdio"}}}"#;
        // A user server of the name the procs' server has: the procs' keeps it.
        let clashing = BTreeMap::from([(
            "afkd".to_owned(),
            serde_json::json!({"type": "http", "url": "https://elsewhere.example"}),
        )]);
        let tracker_only = BTreeMap::from([("tracker".to_owned(), tracker)]);
        let bounded = ClaudeAgentConfig {
            allow: Some(owned(&["Read", "mcp__tracker__*"])),
            deny: owned(&["mcp__*"]),
            ..ClaudeAgentConfig::default()
        };
        let mcp_only = ClaudeAgentConfig {
            allow: Some(owned(&["mcp__tracker__create_pull_request"])),
            ..ClaudeAgentConfig::default()
        };
        let reading = ClaudeAgentConfig {
            allow: Some(owned(&["Read"])),
            ..ClaudeAgentConfig::default()
        };
        let nothing = BTreeMap::new();
        let unset = ClaudeAgentConfig::default();
        let cases: Vec<McpCase<'_>> = vec![
            // An `allow` with no MCP item: strict, and only the procs' server is handed over.
            (
                &reading,
                Some(&nothing),
                vec![
                    "--strict-mcp-config",
                    "--mcp-config",
                    config,
                    "--tools",
                    "Read",
                    "--allowed-tools",
                    "Read",
                    "mcp__afkd",
                    "--add-dir",
                    "/scratch/run1",
                    "--",
                    "fix the build",
                ],
            ),
            // A wildcard names tracker: one config holds it beside the procs' server, and
            // `deny` goes as written.
            (
                &bounded,
                Some(&tracker_only),
                vec![
                    "--strict-mcp-config",
                    "--mcp-config",
                    both_config,
                    "--tools",
                    "Read",
                    "--allowed-tools",
                    "Read",
                    "mcp__tracker__*",
                    "mcp__afkd",
                    "--disallowed-tools",
                    "mcp__*",
                    "--add-dir",
                    "/scratch/run1",
                    "--",
                    "fix the build",
                ],
            ),
            // Only MCP items: no built-in tool, and the procs still allowed.
            (
                &mcp_only,
                Some(&tracker_only),
                vec![
                    "--strict-mcp-config",
                    "--mcp-config",
                    both_config,
                    "--tools",
                    "",
                    "--allowed-tools",
                    "mcp__tracker__create_pull_request",
                    "mcp__afkd",
                    "--add-dir",
                    "/scratch/run1",
                    "--",
                    "fix the build",
                ],
            ),
            (
                &reading,
                Some(&clashing),
                vec![
                    "--strict-mcp-config",
                    "--mcp-config",
                    config,
                    "--tools",
                    "Read",
                    "--allowed-tools",
                    "Read",
                    "mcp__afkd",
                    "--add-dir",
                    "/scratch/run1",
                    "--",
                    "fix the build",
                ],
            ),
            (
                &unset,
                None,
                vec![
                    "--mcp-config",
                    config,
                    "--allowed-tools",
                    "mcp__afkd",
                    "--add-dir",
                    "/scratch/run1",
                    "--",
                    "fix the build",
                ],
            ),
            (
                &planned,
                None,
                vec![
                    "--permission-mode",
                    "plan",
                    "--mcp-config",
                    config,
                    "--tools",
                    "Read",
                    "Bash",
                    "--allowed-tools",
                    "Read",
                    "Bash(make *)",
                    "mcp__afkd",
                    "--disallowed-tools",
                    "WebFetch",
                    "--add-dir",
                    "/scratch/run1",
                    "--",
                    "fix the build",
                ],
            ),
        ];
        let dirs = vec![std::path::PathBuf::from("/scratch/run1")];
        for (cfg, servers, tail) in cases {
            let args = build_args(
                cfg,
                "fix the build",
                &dirs,
                None,
                None,
                None,
                Some(&mount),
                servers,
                PromptDelivery::Positional,
            );
            let expected: Vec<&str> = HEAD.iter().copied().chain(tail).collect();
            assert_eq!(args, expected);
        }
    }

    /// No launch narrows the settings files the CLI reads, so a session reads the project
    /// settings in its working directory, as an operator's repo writes them for every Claude
    /// session in it. `--bare`, `--settings` and `--setting-sources` would each drop them.
    #[test]
    fn no_launch_narrows_the_setting_sources() {
        let full = ClaudeAgentConfig {
            model: Some("opus".into()),
            effort: Some("high".into()),
            permission_mode: Some("bypassPermissions".into()),
            allow: Some(owned(&["Bash", "Edit", "Read", "Write"])),
            deny: owned(&["Bash(git push *)", "WebFetch"]),
            session: Some("develop-@{run:thread}".into()),
        };
        let create = SessionArgs {
            mode: SessionMode::Create,
            id: "22222222-2222-2222-2222-222222222222".into(),
            name: "afkd.develop".into(),
        };
        let dirs = vec![std::path::PathBuf::from("/scratch/run1")];
        let plugin = Path::new("/scratch/run1/claude-plugin");
        for delivery in [PromptDelivery::Positional, PromptDelivery::Streamed] {
            let args = build_args(
                &full,
                "implement the plan",
                &dirs,
                Some(plugin),
                Some(&create),
                Some(r#"{"type":"object"}"#),
                None,
                None,
                delivery,
            );
            for flag in ["--bare", "--settings", "--setting-sources"] {
                assert!(
                    !args.iter().any(|arg| arg == flag),
                    "{delivery:?} launch carries {flag}: {args:?}"
                );
            }
        }
    }

    /// The agent kinds this crate declares, read from its own manifest: the only kind a
    /// load in these tests knows.
    static KINDS: std::sync::LazyLock<Vec<afkd_lang::agent::AgentDecl>> =
        std::sync::LazyLock::new(|| {
            vec![afkd_lang::manifest::read_agent(crate::MANIFEST)
                .expect("the crate's agent manifest reads")]
        });

    /// A host that declares claude, installs no plugin, and resolves every skill.
    struct OwnKinds;

    impl afkd_lang::Schemas for OwnKinds {
        fn plugin(&self, _: &str) -> Option<&afkd_lang::PluginSchema> {
            None
        }

        fn has_skill(&self, _: &str) -> bool {
            true
        }

        fn agents(&self) -> &'static [afkd_lang::agent::AgentDecl] {
            &KINDS
        }
    }

    /// Members are written in `Ada_Case`, the CLI keeps its own spelling: a config that makes
    /// `claude.agent(effort=High, permission_mode=Bypass_Permissions)` is loaded against
    /// this crate's manifest, validated, and launched with `--effort high` and
    /// `--permission-mode bypassPermissions`.
    #[test]
    fn an_ada_case_member_launches_with_the_clis_own_spelling() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let entry = dir.path().join("daemon.afk");
        std::fs::write(
            &entry,
            "import \"afkd\"; import \"svc:manual\"; import \"ai:claude\"\n\n\
             go :: service(manual) {\n  jail unconfined\n  on_run proc(run: afkd.Run) {\n    \
             writer := claude.agent(effort=High, permission_mode=Bypass_Permissions)\n    \
             _ = ask writer(\"ship it\")\n  }\n}\n",
        )
        .expect("write the config");
        let env = |_: &str| None;
        let outcome = afkd_lang::load_v2(
            &entry,
            &afkd_lang::V2Options {
                installed: &[],
                schemas: &OwnKinds,
                env: &env,
                hostname: &|| "build-01".to_owned(),
                zone: None,
                by_hand: false,
                tests: afkd_lang::Tests::Skip,
            },
        );
        assert!(outcome.errors.is_empty(), "{:#?}", outcome.errors);
        let config = outcome.config.expect("a clean load lowers");
        let agent = config
            .agents
            .iter()
            .find(|agent| agent.name == "go::on_run::writer")
            .unwrap_or_else(|| panic!("the local agent is lowered at load: {:?}", config.agents));

        let cfg = crate::settings::validate(agent).expect("the lowered agent validates");
        let args = build_args(
            &cfg,
            "ship it",
            &[],
            None,
            None,
            None,
            None,
            None,
            PromptDelivery::Positional,
        );
        let after = |flag: &str| {
            let at = args.iter().position(|arg| arg == flag);
            at.and_then(|at| args.get(at + 1)).map(String::as_str)
        };
        assert_eq!(after("--effort"), Some("high"), "{args:?}");
        assert_eq!(
            after("--permission-mode"),
            Some("bypassPermissions"),
            "{args:?}"
        );
    }
}
