//! Maps a validated [`ClaudeAgentConfig`] and a run's prompt and dirs onto the `claude`
//! argument vector: a pure total function, since validation already happened.

use std::path::Path;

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
/// among the options before `--`; only a create carries the `-n` label.
pub(crate) fn build_args(
    cfg: &ClaudeAgentConfig,
    prompt: &str,
    add_dirs: &[std::path::PathBuf],
    skill_staging_dir: Option<&Path>,
    session: Option<&SessionArgs>,
    delivery: PromptDelivery,
) -> Vec<String> {
    // One JSON event per line, streamed live into the log; the CLI rejects
    // `--print --output-format stream-json` without `--verbose`.
    let mut args = vec![
        "-p".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
    ];

    // The input side of the framing, only for a streamed prompt: it is what lets afkd
    // speak to a run already started.
    if delivery == PromptDelivery::Streamed {
        args.push("--input-format".to_string());
        args.push("stream-json".to_string());
    }

    // The staged skills plugin, its manifest already written: `--plugin-dir` loads skills
    // from a dir without writing into `.claude/`. Omitted with no skill staged.
    if let Some(dir) = skill_staging_dir {
        args.push("--plugin-dir".to_string());
        args.push(dir.to_string_lossy().into_owned());
    }

    // The CLI accepts an open set of models, so it passes through verbatim.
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

    // Each is variadic; an empty list omits the flag. Entries forward verbatim.
    push_list_flag(&mut args, "--tools", &cfg.tools);
    push_list_flag(&mut args, "--allowed-tools", &cfg.allowed_tools);
    push_list_flag(&mut args, "--disallowed-tools", &cfg.disallowed_tools);

    // Among the options before `--`; only the mint carries the `-n` label.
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

    // The agent-permission surface, not the sandbox bind set: it must hold on an
    // unconfined run too, so scratch rides here unconditionally.
    for dir in add_dirs {
        args.push("--add-dir".to_string());
        args.push(dir.to_string_lossy().into_owned());
    }

    // A literal `--` ends option parsing, or the variadic `--add-dir` would swallow the
    // prompt as one more directory. Only on the positional path: under
    // `--input-format stream-json` the CLI rejects a positional prompt.
    if delivery == PromptDelivery::Positional {
        args.push("--".to_string());
        // Verbatim, safe unescaped because no shell is involved.
        args.push(prompt.to_string());
    }
    args
}

/// Appends a variadic `<flag> <value…>` group, or nothing when the list is empty.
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
