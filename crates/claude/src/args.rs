//! Map a validated [`ClaudeAgentConfig`] + a run's prompt/granted-dirs onto the
//! `claude` argument vector (ADR-0005 decision 3).
//!
//! Pure: a total function over already-validated settings, unit-tested with no
//! process. Validation (recognized effort/permission, unknown keys) happened in
//! [`crate::settings::validate`] at construction time, so this just emits flags.

use std::path::Path;

use crate::settings::ClaudeAgentConfig;

/// Whether a session launch **resumes** an existing conversation or **creates** a
/// new one under a chosen id (ADR-0067). The decision — try resume, cold-start on a
/// miss — lives in [`crate::worker`]; `build_args` only emits the flags the decided
/// mode names, staying a pure total function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionMode {
    /// Continue the conversation at `id` (`--resume <id>`), keeping the same id.
    Resume,
    /// Mint a new conversation at `id` (`--session-id <id>`), labelled `name`
    /// (`-n <name>`) so it is findable in claude's `/resume` picker.
    Create,
}

/// A decided session launch: the [`SessionMode`], the deterministic session `id`
/// (`crate::session`), and the human-readable `name` (the resolved session key) that
/// labels a freshly-minted session. Built by the worker; consumed by [`build_args`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionArgs {
    /// Resume an existing conversation or create a new one.
    pub mode: SessionMode,
    /// The session id — a valid uuid — passed to `--resume`/`--session-id`.
    pub id: String,
    /// The session's display name, set with `-n` only on the create path.
    pub name: String,
}

/// How the run's prompt reaches the CLI, and with it whether the CLI can be spoken
/// to again after it starts.
///
/// The two modes are exclusive: `--input-format stream-json` reads every user
/// message off stdin, so a positional prompt has nowhere to go and the terminator
/// that protects it is not emitted either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptDelivery {
    /// The prompt is the trailing positional argument, after a `--` terminator, and
    /// the CLI's stdin is closed to it. The launch is a monologue: what the run was
    /// told at spawn is everything it will ever hear. Every fire without an attached
    /// [`Inbox`](afkd_engine::inbox::Inbox) takes this path, unchanged.
    Positional,
    /// The prompt is delivered as the first message on stdin, in the CLI's
    /// `stream-json` input framing (`--input-format stream-json`), and the pipe stays
    /// open. Further messages written to it are queued into the same conversation and
    /// picked up at the running turn's next tool boundary; the session ends when the
    /// pipe closes, not when the agent first falls silent. Taken only when the fire
    /// carries an inbox, so a producer exists to write those messages.
    Streamed,
}

/// Build the `claude` argument vector for a run.
///
/// `max_turns` is deliberately absent: `claude` 2.1.168 has no `--max-turns`
/// flag, so the setting left the DSL entirely (ADR-0006 §7); the turn bound is
/// left to the result subtype (`Unfinished`) plus the engine's core-guaranteed
/// deadline.
///
/// `session` is the already-decided [`SessionArgs`] (`None` ⇒ a cold session, the
/// unchanged pre-ADR-0067 vector). Its flags sit among the options, before the `--`
/// terminator — a `Resume` emits `--resume <id>`, a `Create` emits
/// `-n <name> --session-id <id>` (the `-n` label accompanies the *mint* only).
pub(crate) fn build_args(
    cfg: &ClaudeAgentConfig,
    prompt: &str,
    add_dirs: &[std::path::PathBuf],
    skill_staging_dir: Option<&Path>,
    session: Option<&SessionArgs>,
    delivery: PromptDelivery,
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

    // The input side of the same framing, emitted only for a `Streamed` prompt: it
    // makes the CLI read user messages off stdin for as long as the pipe is open,
    // which is what lets afkd speak to a run it has already started. Absent, the CLI
    // takes the one positional prompt below and never reads stdin at all.
    if delivery == PromptDelivery::Streamed {
        args.push("--input-format".to_string());
        args.push("stream-json".to_string());
    }

    // Point the CLI at the staged skills plugin (ADR-0017 Revision §2): the engine
    // staged this agent's resolved skills, flat, under `<dir>/skills/` and the
    // provider wrote `<dir>/.claude-plugin/plugin.json` host-side before the spawn
    // (see `crate::plugin`). `--plugin-dir` is the one mechanism that loads skills
    // from an arbitrary dir without writing into `.claude/`. Omitted entirely when
    // the agent staged no skill, so a skill-less agent gets no `--plugin-dir`.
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

    // The session flags (ADR-0067), among the options before the `--`. `--resume`
    // continues an existing conversation keeping its id; `--session-id` mints a new
    // one, and only the mint carries the `-n` display label (a resume already has
    // its name). The resume-vs-create decision was made in the worker.
    if let Some(session) = session {
        match session.mode {
            SessionMode::Resume => {
                args.push("--resume".to_string());
                args.push(session.id.clone());
            }
            SessionMode::Create => {
                args.push("-n".to_string());
                args.push(session.name.clone());
                args.push("--session-id".to_string());
                args.push(session.id.clone());
            }
        }
    }

    // One `--add-dir` per agent-reachable directory: the per-run scratch dir (where
    // the run's artifacts and staged skills live) plus any worktree backing store.
    // This is the AGENT-permission surface, not the sandbox bind set — it must hold
    // on an unconfined run too, so scratch rides here unconditionally even though a
    // confining backend binds it only when the policy names it (ADR-0011 §4.3).
    for dir in add_dirs {
        push_dir(&mut args, dir);
    }

    // A literal `--` ends option parsing before the prompt positional. Without
    // it, the variadic `--add-dir <directories...>` (and any other variadic
    // flag) would swallow the prompt as one more directory, leaving claude with
    // no prompt — it then errors "Input must be provided either through stdin or
    // as a prompt argument when using --print". The `--` makes the prompt
    // unambiguously positional regardless of what precedes it.
    // …but only on the positional path. Under `--input-format stream-json` the CLI
    // rejects a positional prompt (input must come from stdin), so neither the
    // terminator nor the prompt is emitted and the caller writes the prompt as the
    // first stdin message instead.
    if delivery == PromptDelivery::Positional {
        args.push("--".to_string());
        // The prompt is the final positional argument, passed verbatim — safe
        // unescaped because we spawn without a shell.
        args.push(prompt.to_string());
    }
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
/// `--disallowed-tools` (ADR-0013 §1). An empty list emits no flag at all.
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
            session: None,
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
            None,
            PromptDelivery::Positional,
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
    fn forwards_either_permission_mode_spelling_verbatim() {
        // `manual` (claude 2.1.220) and `default` (its pre-rename spelling, still an
        // accepted alias) are both passed through untouched: whichever string cleared
        // `settings::PERMISSION_MODES` is the string that reaches argv, immediately
        // after the flag. Located by index rather than compared as a whole vector —
        // the flag order is `maps_validated_flags_with_prompt_last`'s to own.
        for mode in ["manual", "default"] {
            let args = build_args(
                &cfg(None, None, Some(mode)),
                "go",
                &[],
                None,
                None,
                PromptDelivery::Positional,
            );
            let flag_at = args
                .iter()
                .position(|a| a == "--permission-mode")
                .unwrap_or_else(|| panic!("`{mode}`: --permission-mode emitted"));
            assert_eq!(args[flag_at + 1], mode);
        }
    }

    #[test]
    fn separates_prompt_from_variadic_add_dir() {
        // The variadic `--add-dir <directories...>` must not swallow the prompt:
        // a `--` has to sit immediately before the prompt, which stays last.
        let dirs: Vec<std::path::PathBuf> = ["/scratch/run1", "/skills/foo", "/skills/bar"]
            .iter()
            .map(Into::into)
            .collect();
        let args = build_args(
            &cfg(None, None, None),
            "do the thing",
            &dirs,
            None,
            None,
            PromptDelivery::Positional,
        );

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
    fn a_bare_config_emits_only_the_fixed_flags_and_the_prompt() {
        // The whole absent-optionals contract in one exact-vector equality: with no
        // model, no permission mode, no tool lists, no session and no staged plugin,
        // the argv is *exactly* the fixed prefix plus the prompt. Equality — not a
        // sheaf of `!contains` checks — is the proof: it forbids `--max-turns`, a
        // bare `json` output format, `--plugin-dir`, `--tools`/`--allowed-tools`/
        // `--disallowed-tools` and any session flag simultaneously, and it also
        // catches a flag nobody thought to write a negative assertion for.
        //
        // That absence is afkd's **stated** position, not an oversight: afkd emits no
        // tool-permission flag and no `--permission-mode` the operator did not write,
        // so the vendor CLI's own default stands and the agent's authority is entirely
        // the operator's to set (ADR-0081 §3). This equality is that position's drift
        // guard — a default floor added here goes red on the vector, not on a `grep`.
        let args = build_args(
            &cfg(None, None, None),
            "do the thing",
            &[],
            None,
            None,
            PromptDelivery::Positional,
        );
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
    }

    #[test]
    fn emits_plugin_dir_for_a_staged_skills_plugin() {
        // ADR-0017 Revision §2: a staged plugin dir under scratch is pointed at with
        // `--plugin-dir <dir>`; it sits among the options, before the `--`/prompt.
        let staged = std::path::PathBuf::from("/scratch/run1/claude-plugin");
        let args = build_args(
            &cfg(None, None, None),
            "go",
            &[],
            Some(&staged),
            None,
            PromptDelivery::Positional,
        );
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
        let args = build_args(&c, "go", &[], None, None, PromptDelivery::Positional);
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

    // (b) All three lists unset ⇒ none of the flags appear, and (d) a `None`
    // session leaks no session flag: both fall out of the exact-vector equality in
    // `a_bare_config_emits_only_the_fixed_flags_and_the_prompt`.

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
        let args = build_args(
            &merged,
            "review only",
            &[],
            None,
            None,
            PromptDelivery::Positional,
        );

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

    #[test]
    fn resume_mode_emits_only_resume_before_the_terminator() {
        // A `Resume` session pushes `--resume <id>` among the options, before the
        // `--`, and carries NO `-n` (the name accompanies a mint only).
        let session = SessionArgs {
            mode: SessionMode::Resume,
            id: "11111111-1111-1111-1111-111111111111".into(),
            name: "digest".into(),
        };
        let args = build_args(
            &cfg(None, None, None),
            "go",
            &[],
            None,
            Some(&session),
            PromptDelivery::Positional,
        );
        let resume_at = args.iter().position(|a| a == "--resume").expect("--resume");
        assert_eq!(args[resume_at + 1], "11111111-1111-1111-1111-111111111111");
        assert!(!args.iter().any(|a| a == "-n"), "no -n on the resume path");
        assert!(!args.iter().any(|a| a == "--session-id"));
        // The session flags precede the `--` terminator/prompt.
        let dashes = args.iter().position(|a| a == "--").expect("`--`");
        assert!(resume_at < dashes, "--resume must precede the `--`");
    }

    #[test]
    fn create_mode_emits_name_and_session_id_before_the_terminator() {
        // A `Create` session pushes `-n <name> --session-id <id>` among the options,
        // before the `--`, and no `--resume`.
        let session = SessionArgs {
            mode: SessionMode::Create,
            id: "22222222-2222-2222-2222-222222222222".into(),
            name: "groom-card-42".into(),
        };
        let args = build_args(
            &cfg(None, None, None),
            "go",
            &[],
            None,
            Some(&session),
            PromptDelivery::Positional,
        );
        assert!(args.windows(2).any(|w| w == ["-n", "groom-card-42"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--session-id", "22222222-2222-2222-2222-222222222222"]));
        assert!(
            !args.iter().any(|a| a == "--resume"),
            "no --resume on the mint path"
        );
        let id_at = args.iter().position(|a| a == "--session-id").unwrap();
        let dashes = args.iter().position(|a| a == "--").expect("`--`");
        assert!(id_at < dashes, "--session-id must precede the `--`");
    }
}
