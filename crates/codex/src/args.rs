//! Map a validated [`CodexAgentConfig`] + a run's prompt onto the `codex` argument
//! vector.
//!
//! Pure: a total function over already-validated settings, unit-tested with no
//! process. Validation (a recognized effort, unknown keys) happened in
//! [`crate::settings::validate`] at construction time, so this just emits flags.
//!
//! This is the **one** place the codex CLI's spelling lives, which is deliberate: the
//! flags below are read from the vendor's 0.147.0 documentation and source rather than
//! from a live binary, so a correction once the CLI is installed is a one-line diff
//! here against the exact-vector expectations in this module's tests.

use crate::settings::CodexAgentConfig;

/// Build the `codex` argument vector for a run, continuing the thread id `resume` when
/// it is `Some`.
///
/// ```text
/// codex exec [resume <thread-id>]
///            --json
///            --sandbox danger-full-access
///            -c approval_policy=never
///            --skip-git-repo-check
///            [--model <model>]
///            [-c model_reasoning_effort=<effort>]
///            -- <prompt>
/// ```
///
/// `exec` is the non-interactive run mode. `--json` makes stdout a JSONL event stream
/// (without it, progress goes to stderr and only the final message to stdout), and it
/// is passed on **every** run — that is what guarantees a `thread.started` line, which
/// [`crate::worker`] both records as the session's thread id and uses to tell a
/// resume-miss from a genuine empty reply.
///
/// The three fixed posture flags hand codex's *own* sandbox and approval gates off to
/// afkd (ADR-0011/ADR-0013 §6): `exec` defaults to `--sandbox read-only`,
/// which would silently stop every codex agent from editing anything, and there is no
/// human to answer an approval prompt in an unattended run. `--skip-git-repo-check`
/// is required because codex refuses to run outside a git repository and afkd runs
/// agents wherever the service's `work_dir` points. **The OS sandbox stays the
/// boundary** — these switches only stop codex from imposing a second, narrower one
/// inside it.
///
/// There is no reachability flag: codex has no `--add-dir` analogue, and under
/// `danger-full-access` it imposes no path restriction of its own, so agent reach is
/// the OS sandbox alone (ADR-0011 §4.3). `session` is not a flag either — it resolves
/// to the `resume` positional through the provider's key → thread-id map.
///
/// Codex mints its own ids and has no `--session-id`, so there is no "create under a
/// chosen id" mode to carry — a cold launch is simply `None`, and the resume-vs-cold
/// *decision* lives in [`crate::worker`] so `build_args` stays a pure emitter.
pub(crate) fn build_args(
    cfg: &CodexAgentConfig,
    prompt: &str,
    resume: Option<&str>,
) -> Vec<String> {
    let mut args = vec!["exec".to_string()];

    // The resume id is a **positional of the `exec` subcommand**
    // (`codex exec resume <SESSION_ID> "<prompt>"`), so it precedes every option.
    if let Some(thread_id) = resume {
        args.push("resume".to_string());
        args.push(thread_id.to_string());
    }

    args.push("--json".to_string());
    args.push("--sandbox".to_string());
    args.push("danger-full-access".to_string());
    args.push("-c".to_string());
    args.push("approval_policy=never".to_string());
    args.push("--skip-git-repo-check".to_string());

    // The model name passes through verbatim — the CLI accepts an open set, so there
    // is nothing to validate against (and afkd keeps no codex model catalog).
    if let Some(model) = &cfg.model {
        args.push("--model".to_string());
        args.push(model.clone());
    }
    // Effort has no flag of its own: it is a config override, whose value parses as
    // TOML and falls back to a literal string — a bare level word is the latter.
    if let Some(effort) = &cfg.effort {
        args.push("-c".to_string());
        args.push(format!("model_reasoning_effort={effort}"));
    }

    // A literal `--` ends option parsing before the prompt positional, so a prompt
    // beginning with `-` can never be read as a flag (the same terminator the claude
    // path emits, for the same reason).
    args.push("--".to_string());

    // The prompt is the final positional argument, passed verbatim — safe unescaped
    // because we spawn without a shell.
    args.push(prompt.to_string());
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_args_per_shape() {
        // The posture group every run carries, between the subcommand (and its resume
        // positional) and the optional flags.
        const POSTURE: [&str; 6] = [
            "--json",
            "--sandbox",
            "danger-full-access",
            "-c",
            "approval_policy=never",
            "--skip-git-repo-check",
        ];
        // (model, effort, resume, prompt, what sits between `exec` and the posture,
        // the flags between the posture and `--`). The expected argv is exact, which
        // also forbids an `--ephemeral` (it would delete the rollout a later `resume`
        // needs) and an `--add-dir` (codex has none; reach is the OS sandbox alone).
        let thread = "0199a213-81c0-7800-8aa1-bbab2a035a53";
        // A prompt a naive vector would let the option parser eat: a leading `-`,
        // several lines, wide text. It stays the last element, byte for byte.
        let adversarial = "--not-a-flag\nfix the デプロイ job\n  keep it small";
        type Case<'a> = (
            Option<&'a str>,
            Option<&'a str>,
            Option<&'a str>,
            &'a str,
            Vec<&'a str>,
            Vec<&'a str>,
        );
        let cases: Vec<Case> = vec![
            (None, None, None, "do the thing", vec![], vec![]),
            (
                Some("gpt-5.1-codex"),
                Some("high"),
                None,
                "review the diff",
                vec![],
                vec![
                    "--model",
                    "gpt-5.1-codex",
                    "-c",
                    "model_reasoning_effort=high",
                ],
            ),
            // The resume id is a positional of `exec`, ahead of every option.
            (
                Some("gpt-5.1-codex"),
                None,
                Some(thread),
                "go on",
                vec!["resume", thread],
                vec!["--model", "gpt-5.1-codex"],
            ),
            (
                None,
                Some("minimal"),
                None,
                adversarial,
                vec![],
                vec!["-c", "model_reasoning_effort=minimal"],
            ),
        ];
        for (model, effort, resume, prompt, head, flags) in cases {
            let cfg = CodexAgentConfig {
                model: model.map(Into::into),
                effort: effort.map(Into::into),
                session: None,
            };
            let mut expected = vec!["exec"];
            expected.extend(head);
            expected.extend(POSTURE);
            expected.extend(flags);
            expected.extend(["--", prompt]);
            assert_eq!(build_args(&cfg, prompt, resume), expected);
        }
    }
}
