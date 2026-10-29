//! Maps a validated [`CodexAgentConfig`] and a run's prompt onto the `codex` argument
//! vector. The one place the CLI's spelling lives: the flags come from the vendor's
//! 0.147.0 docs and source, not a live binary, so a correction is a one-line diff here.

use crate::settings::CodexAgentConfig;

/// Builds the `codex` argument vector for a run, continuing thread `resume` when `Some`:
/// `codex exec [resume <id>] --json --sandbox danger-full-access -c approval_policy=never
/// --skip-git-repo-check [--model <m>] [-c model_reasoning_effort=<e>] -- <prompt>`.
///
/// `--json` on every run guarantees the `thread.started` line the worker records and
/// tells a resume miss by. The posture flags hand codex's own sandbox and approvals to
/// afkd: `exec` defaults to a read-only sandbox that would stop every edit, nobody can
/// answer an approval prompt, and codex refuses to run outside a git repository. The OS
/// sandbox stays the boundary, and with no `--add-dir` analogue it is the agent's only
/// reach limit.
pub(crate) fn build_args(
    cfg: &CodexAgentConfig,
    prompt: &str,
    resume: Option<&str>,
) -> Vec<String> {
    let mut args = vec!["exec".to_string()];

    // The resume id is a positional of `exec`, so it precedes every option.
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

    // The CLI accepts an open set of models, so it passes through verbatim.
    if let Some(model) = &cfg.model {
        args.push("--model".to_string());
        args.push(model.clone());
    }
    // A config override whose value falls back to a literal string, as a bare word does.
    if let Some(effort) = &cfg.effort {
        args.push("-c".to_string());
        args.push(format!("model_reasoning_effort={effort}"));
    }

    // A literal `--` ends option parsing, so a prompt beginning with `-` is never a flag.
    args.push("--".to_string());

    // Verbatim, safe unescaped because no shell is involved.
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
        let cases: Vec<Case<'_>> = vec![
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
