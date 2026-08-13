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

/// A decided session launch: the codex **thread id** this fire resumes. Built by the
/// worker from [`crate::store`]; consumed by [`build_args`].
///
/// Codex mints its own ids and has no `--session-id`, so there is no "create under a
/// chosen id" mode to carry — a cold launch is simply `None`, and the resume-vs-cold
/// *decision* lives in [`crate::worker`] so `build_args` stays a pure emitter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionArgs {
    /// The codex thread id to continue (`codex exec resume <id>`).
    pub thread_id: String,
}

/// Build the `codex` argument vector for a run.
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
pub(crate) fn build_args(
    cfg: &CodexAgentConfig,
    prompt: &str,
    session: Option<&SessionArgs>,
) -> Vec<String> {
    let mut args = vec!["exec".to_string()];

    // The resume id is a **positional of the `exec` subcommand**
    // (`codex exec resume <SESSION_ID> "<prompt>"`), so it precedes every option.
    if let Some(session) = session {
        args.push("resume".to_string());
        args.push(session.thread_id.clone());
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

    fn cfg(model: Option<&str>, effort: Option<&str>) -> CodexAgentConfig {
        CodexAgentConfig {
            model: model.map(Into::into),
            effort: effort.map(Into::into),
            session: None,
        }
    }

    #[test]
    fn a_bare_config_emits_only_the_fixed_flags_and_the_prompt() {
        // The whole absent-optionals contract in one exact-vector equality: with no
        // model, no effort and no session, the argv is *exactly* the fixed posture
        // group plus the prompt. Equality — not a sheaf of `!contains` checks — is the
        // proof: it forbids `--model`, an effort override, a `resume` positional, an
        // `--ephemeral`, and any flag nobody thought to write a negative for.
        let args = build_args(&cfg(None, None), "do the thing", None);
        assert_eq!(
            args,
            vec![
                "exec",
                "--json",
                "--sandbox",
                "danger-full-access",
                "-c",
                "approval_policy=never",
                "--skip-git-repo-check",
                "--",
                "do the thing",
            ]
        );
    }

    #[test]
    fn maps_validated_flags_with_prompt_last() {
        let args = build_args(
            &cfg(Some("gpt-5.1-codex"), Some("high")),
            "review the diff",
            None,
        );
        assert_eq!(
            args,
            vec![
                "exec",
                "--json",
                "--sandbox",
                "danger-full-access",
                "-c",
                "approval_policy=never",
                "--skip-git-repo-check",
                "--model",
                "gpt-5.1-codex",
                "-c",
                "model_reasoning_effort=high",
                "--",
                "review the diff",
            ]
        );
    }

    #[test]
    fn resume_emits_the_thread_id_positionally_after_exec() {
        // `codex exec resume <id> …`: the subcommand positional pair sits immediately
        // after `exec`, ahead of every option, and the prompt still trails a `--`.
        let session = SessionArgs {
            thread_id: "0199a213-81c0-7800-8aa1-bbab2a035a53".into(),
        };
        let args = build_args(&cfg(Some("gpt-5.1-codex"), None), "go on", Some(&session));
        assert_eq!(
            args,
            vec![
                "exec",
                "resume",
                "0199a213-81c0-7800-8aa1-bbab2a035a53",
                "--json",
                "--sandbox",
                "danger-full-access",
                "-c",
                "approval_policy=never",
                "--skip-git-repo-check",
                "--model",
                "gpt-5.1-codex",
                "--",
                "go on",
            ]
        );
    }

    #[test]
    fn separates_prompt_from_the_options() {
        // An adversarial prompt: it begins with a `-`, spans several lines, and carries
        // wide/unicode text — exactly what a naive vector would let the option parser
        // eat. The `--` sits immediately before it and it stays the final element,
        // passed through byte-for-byte (no shell, so no escaping).
        let prompt = "--not-a-flag\nfix the デプロイ job\n  keep it small";
        let args = build_args(&cfg(None, Some("minimal")), prompt, None);
        assert_eq!(args.last().map(String::as_str), Some(prompt));
        assert_eq!(args[args.len() - 2], "--");
        assert!(
            args.iter().filter(|a| *a == "--").count() == 1,
            "exactly one terminator: {args:?}"
        );
    }

    #[test]
    fn no_ephemeral_and_no_reachability_flag_is_ever_emitted() {
        // Two negatives the vector equalities above already carry, named so the reason
        // survives: `--ephemeral` would delete the rollout a later `resume` needs, and
        // codex has no `--add-dir` analogue — agent reach is the OS sandbox alone.
        let session = SessionArgs {
            thread_id: "t-1".into(),
        };
        for args in [
            build_args(&cfg(None, None), "p", None),
            build_args(&cfg(Some("m"), Some("low")), "p", Some(&session)),
        ] {
            assert!(!args.iter().any(|a| a == "--ephemeral"), "{args:?}");
            assert!(!args.iter().any(|a| a == "--add-dir"), "{args:?}");
        }
    }
}
