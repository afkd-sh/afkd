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
    /// told at spawn is everything it will ever hear. Every run without an attached
    /// [`Inbox`](afkd_engine::inbox::Inbox) takes this path, unchanged.
    Positional,
    /// The prompt is delivered as the first message on stdin, in the CLI's
    /// `stream-json` input framing (`--input-format stream-json`), and the pipe stays
    /// open. Further messages written to it are queued into the same conversation and
    /// picked up at the running turn's next tool boundary; the session ends when the
    /// pipe closes, not when the agent first falls silent. Taken only when the run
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
        args.push("--add-dir".to_string());
        args.push(dir.to_string_lossy().into_owned());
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

    fn owned(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).into()).collect()
    }

    #[test]
    fn build_args_per_shape() {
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
        let tooled = ClaudeAgentConfig {
            tools: owned(&["Read", "Edit", "Bash"]),
            allowed_tools: owned(&["Bash(git *)", "Bash(cargo *)"]),
            disallowed_tools: owned(&["Bash(rm *)", "WebFetch"]),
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
        let cases: Vec<Case> = vec![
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
            // The three lists forward verbatim, the `Bash(git *)` rule grammar included.
            (
                &tooled,
                &[],
                None,
                None,
                PromptDelivery::Positional,
                vec![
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
                    "do the thing",
                ],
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
            let args = build_args(cfg, "do the thing", &dirs, plugin, session, delivery);
            let expected: Vec<&str> = HEAD.iter().copied().chain(tail).collect();
            assert_eq!(args, expected);
        }
    }
}
