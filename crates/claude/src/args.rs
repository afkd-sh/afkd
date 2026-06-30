//! Map a validated [`ClaudeAgentConfig`] + a run's prompt/granted-dirs onto the
//! `claude` argument vector (ADR-0005 decision 3).
//!
//! Pure: a total function over already-validated settings, unit-tested with no
//! process. Validation (recognized effort/permission, unknown keys) happened in
//! [`crate::settings::validate`] at construction time, so this just emits flags.

use std::path::Path;

use crate::settings::ClaudeAgentConfig;

/// Build the `claude` argument vector for a run.
///
/// `max_turns` is deliberately absent: `claude` 2.1.168 has no `--max-turns`
/// flag, so the setting left the DSL entirely (ADR-0006 §7); the turn bound is
/// left to the result subtype (`Unfinished`) plus the engine's core-guaranteed
/// deadline.
pub fn build_args(
    cfg: &ClaudeAgentConfig,
    prompt: &str,
    granted_dirs: &[std::path::PathBuf],
    skill_staging_dir: Option<&Path>,
) -> Vec<String> {
    // `stream-json` emits one JSON event per line as the run proceeds (so the worker
    // can stream them live into the service log), while the terminal `result`
    // envelope still drives the `RunOutcome`. The installed CLI rejects
    // `--print --output-format stream-json` unless `--verbose` rides along, so the
    // companion flag is a fixed part of the group (ADR-0035).
    let mut args = vec![
        "-p".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
    ];

    // Point the CLI at the staged skills plugin (ADR-0017 Revision §2): the engine
    // staged this agent's resolved skills, flat, under `<dir>/skills/` and the
    // provider wrote `<dir>/.claude-plugin/plugin.json` host-side before the spawn
    // (see `crate::plugin`). `--plugin-dir` is the one mechanism that loads skills
    // from an arbitrary dir without writing into `.claude/`. Omitted entirely when
    // the agent staged no skill, so a skill-less agent launches exactly as before.
    if let Some(dir) = skill_staging_dir {
        args.push("--plugin-dir".to_string());
        args.push(dir.to_string_lossy().into_owned());
    }

    // The model name passes through verbatim — the CLI accepts an open set, so
    // there is nothing to validate against.
    if let Some(model) = &cfg.model {
        args.push("--model".to_string());
        args.push(model.clone());
    }
    if let Some(effort) = &cfg.effort {
        args.push("--effort".to_string());
        args.push(effort.clone());
    }
    if let Some(mode) = &cfg.permission_mode {
        args.push("--permission-mode".to_string());
        args.push(mode.clone());
    }

    // Tool-permission flags (ADR-0013). Each is a variadic flag (`--tools
    // <names…>`); an unset list omits the flag entirely. List entries forward
    // VERBATIM — `allowed_tools`/`disallowed_tools` carry Claude's rule grammar
    // (`Bash(git *)`), which afkd never parses (ADR-0013 §4).
    push_list_flag(&mut args, "--tools", &cfg.tools);
    push_list_flag(&mut args, "--allowed-tools", &cfg.allowed_tools);
    push_list_flag(&mut args, "--disallowed-tools", &cfg.disallowed_tools);

    // One --add-dir per granted reachable directory (the per-run scratch dir,
    // plus any resolved skill dirs).
    for dir in granted_dirs {
        push_dir(&mut args, dir);
    }

    // A literal `--` ends option parsing before the prompt positional. Without
    // it, the variadic `--add-dir <directories...>` (and any other variadic
    // flag) would swallow the prompt as one more directory, leaving claude with
    // no prompt — it then errors "Input must be provided either through stdin or
    // as a prompt argument when using --print". The `--` makes the prompt
    // unambiguously positional regardless of what precedes it.
    args.push("--".to_string());

    // The prompt is the final positional argument, passed verbatim — safe
    // unescaped because we spawn without a shell.
    args.push(prompt.to_string());
    args
}

/// Append a `--add-dir <dir>` pair for one granted directory.
fn push_dir(args: &mut Vec<String>, dir: &Path) {
    args.push("--add-dir".to_string());
    args.push(dir.to_string_lossy().into_owned());
}

/// Append a variadic `<flag> <value…>` group, or nothing when the list is empty.
///
/// The flag name appears once, followed by each list entry verbatim — the
/// variadic spelling the `claude` CLI uses for `--tools`/`--allowed-tools`/
/// `--disallowed-tools` (ADR-0013 §1). An empty list emits no flag at all, so an
/// agent that sets none behaves exactly as before.
fn push_list_flag(args: &mut Vec<String>, flag: &str, values: &[String]) {
    if values.is_empty() {
        return;
    }
    args.push(flag.to_string());
    args.extend(values.iter().cloned());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(model: Option<&str>, effort: Option<&str>, mode: Option<&str>) -> ClaudeAgentConfig {
        ClaudeAgentConfig {
            model: model.map(Into::into),
            effort: effort.map(Into::into),
            permission_mode: mode.map(Into::into),
            tools: Vec::new(),
            allowed_tools: Vec::new(),
            disallowed_tools: Vec::new(),
        }
    }

    fn owned(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).into()).collect()
    }

    #[test]
    fn maps_validated_flags_with_prompt_last() {
        let args = build_args(
            &cfg(Some("opus"), Some("high"), Some("acceptEdits")),
            "do the thing",
            &["/scratch/run1".into()],
            None,
        );
        assert_eq!(
            args,
            vec![
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--model",
                "opus",
                "--effort",
                "high",
                "--permission-mode",
                "acceptEdits",
                "--add-dir",
                "/scratch/run1",
                "--",
                "do the thing",
            ]
        );
    }

    #[test]
    fn separates_prompt_from_variadic_add_dir() {
        // The variadic `--add-dir <directories...>` must not swallow the prompt:
        // a `--` has to sit immediately before the prompt, which stays last.
        let dirs: Vec<std::path::PathBuf> = ["/scratch/run1", "/skills/foo", "/skills/bar"]
            .iter()
            .map(Into::into)
            .collect();
        let args = build_args(&cfg(None, None, None), "do the thing", &dirs, None);

        let last = args.last().expect("non-empty");
        assert_eq!(last, "do the thing", "prompt must be the final element");
        assert_eq!(
            args[args.len() - 2],
            "--",
            "`--` must sit immediately before the prompt"
        );
        for dir in ["/scratch/run1", "/skills/foo", "/skills/bar"] {
            assert!(args.iter().any(|a| a == dir), "missing --add-dir {dir}");
        }
    }

    #[test]
    fn omits_absent_optionals_and_never_passes_max_turns() {
        let args = build_args(&cfg(None, None, None), "do the thing", &[], None);
        assert_eq!(
            args,
            vec![
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--",
                "do the thing"
            ]
        );
        assert!(!args.iter().any(|a| a.contains("max-turns")));
        // `json` is no longer the output format — `stream-json` replaced it.
        assert!(!args.iter().any(|a| a == "json"));
        // No staged plugin ⇒ no `--plugin-dir`.
        assert!(!args.iter().any(|a| a == "--plugin-dir"));
    }

    #[test]
    fn emits_plugin_dir_for_a_staged_skills_plugin() {
        // ADR-0017 Revision §2: a staged plugin dir under scratch is pointed at with
        // `--plugin-dir <dir>`; it sits among the options, before the `--`/prompt.
        let staged = std::path::PathBuf::from("/scratch/run1/claude-plugin");
        let args = build_args(&cfg(None, None, None), "go", &[], Some(&staged));
        let flag_at = args
            .iter()
            .position(|a| a == "--plugin-dir")
            .expect("--plugin-dir emitted");
        assert_eq!(args[flag_at + 1], "/scratch/run1/claude-plugin");
        // The prompt is still the final positional, after a `--`.
        assert_eq!(args.last().unwrap(), "go");
        assert_eq!(args[args.len() - 2], "--");
        // `--plugin-dir` precedes the `--` terminator.
        assert!(flag_at < args.len() - 2);
    }

    /// (a) All three tool-permission lists set → all three variadic flags emit,
    /// each entry forwarded VERBATIM including the `Bash(git *)` rule grammar.
    #[test]
    fn emits_all_three_tool_flags_verbatim_when_set() {
        let mut c = cfg(None, None, None);
        c.tools = owned(&["Read", "Edit", "Bash"]);
        c.allowed_tools = owned(&["Bash(git *)", "Bash(cargo *)"]);
        c.disallowed_tools = owned(&["Bash(rm *)", "WebFetch"]);
        let args = build_args(&c, "go", &[], None);
        assert_eq!(
            args,
            vec![
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--tools",
                "Read",
                "Edit",
                "Bash",
                "--allowed-tools",
                "Bash(git *)",
                "Bash(cargo *)",
                "--disallowed-tools",
                "Bash(rm *)",
                "WebFetch",
                "--",
                "go",
            ]
        );
    }

    /// (b) All three lists unset → none of the flags appear at all.
    #[test]
    fn omits_all_tool_flags_when_unset() {
        let args = build_args(&cfg(None, None, None), "go", &[], None);
        for flag in ["--tools", "--allowed-tools", "--disallowed-tools"] {
            assert!(
                !args.iter().any(|a| a == flag),
                "{flag} must be absent when unset"
            );
        }
    }

    /// (c) A call-site override of just `disallowed_tools` replaces that value
    /// while every other worker key is kept — the ADR-0007 §5 recursive `worker`
    /// merge lives in `crates/config`; here we assert the resulting claude-side
    /// config (an overridden `disallowed_tools`, original `tools`/`allowed_tools`)
    /// emits the merged values.
    #[test]
    fn reflects_call_site_disallowed_tools_override() {
        // Definition's universe + allow rules survive; deny rules are replaced.
        let mut merged = cfg(Some("sonnet"), None, Some("acceptEdits"));
        merged.tools = owned(&["Read", "Edit", "Bash"]);
        merged.allowed_tools = owned(&["Bash(git *)"]);
        merged.disallowed_tools = owned(&["Write", "Edit", "Bash"]); // override
        let args = build_args(&merged, "review only", &[], None);

        // The override value is what gets emitted.
        let deny_at = args.iter().position(|a| a == "--disallowed-tools").unwrap();
        assert_eq!(&args[deny_at + 1..deny_at + 4], ["Write", "Edit", "Bash"]);
        // The other worker keys are kept, not clobbered by the merge.
        assert!(args.iter().any(|a| a == "sonnet"));
        assert!(args.iter().any(|a| a == "acceptEdits"));
        assert!(args
            .windows(2)
            .any(|w| w == ["--allowed-tools", "Bash(git *)"]));
        assert!(args.windows(2).any(|w| w == ["--tools", "Read"]));
    }
}
