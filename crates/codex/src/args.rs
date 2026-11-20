//! Maps a validated [`CodexAgentConfig`] and a run's prompt onto the `codex` argument
//! vector. The one place the CLI's spelling lives: the flags come from the vendor's
//! 0.147.0 docs and source, not a live binary, so a correction is a one-line diff here.

use std::path::Path;

use afkd_engine::mcp;
use afkd_engine::tools::ToolMount;

use crate::settings::CodexAgentConfig;

/// Builds the `codex` argument vector for a run, continuing thread `resume` when `Some`:
/// `codex exec [resume <id>] --json --sandbox danger-full-access -c approval_policy=never
/// --skip-git-repo-check [-c mcp_servers.afkd.command=<c> -c mcp_servers.afkd.args=<a>]
/// [--output-schema <file>] [--model <m>] [-c model_reasoning_effort=<e>] -- <prompt>`,
/// where `tools` is the server of the procs the agent may call (reference §7.6) and
/// `schema_file` holds a typed agent's reply schema.
///
/// `--json` on every run guarantees the `thread.started` line the worker records and
/// tells a resume miss by. The posture flags hand codex's own sandbox and approvals to
/// afkd: `exec` defaults to a read-only sandbox that would stop every edit, nobody can
/// answer an approval prompt, and codex refuses to run outside a git repository. The OS
/// sandbox stays the boundary, and with no `--add-dir` analogue it is the agent's only
/// reach limit. With no approvals, the agent calls its procs without a prompt.
pub(crate) fn build_args(
    cfg: &CodexAgentConfig,
    prompt: &str,
    resume: Option<&str>,
    tools: Option<&ToolMount>,
    schema_file: Option<&Path>,
) -> Vec<String> {
    let mut args = vec!["exec".to_owned()];

    // The resume id is a positional of `exec`, so it precedes every option.
    if let Some(thread_id) = resume {
        args.push("resume".to_owned());
        args.push(thread_id.to_owned());
    }

    args.push("--json".to_owned());
    args.push("--sandbox".to_owned());
    args.push("danger-full-access".to_owned());
    args.push("-c".to_owned());
    args.push("approval_policy=never".to_owned());
    args.push("--skip-git-repo-check".to_owned());

    // The server of the agent's procs, as config overrides whose values are TOML: a JSON
    // string or array of strings reads the same in TOML.
    if let Some(mount) = tools {
        let command = serde_json::Value::from(mount.command.to_string_lossy());
        let server = format!("mcp_servers.{}", mcp::SERVER);
        args.push("-c".to_owned());
        args.push(format!("{server}.command={command}"));
        args.push("-c".to_owned());
        args.push(format!(
            "{server}.args={}",
            serde_json::Value::from(mount.args.clone())
        ));
    }

    // A typed reply: the final message is JSON that fits the schema in the file.
    if let Some(file) = schema_file {
        args.push("--output-schema".to_owned());
        args.push(file.to_string_lossy().into_owned());
    }

    // The CLI accepts an open set of models, so it passes through verbatim.
    if let Some(model) = &cfg.model {
        args.push("--model".to_owned());
        args.push(model.clone());
    }
    // A config override whose value falls back to a literal string, as a bare word does.
    if let Some(effort) = &cfg.effort {
        args.push("-c".to_owned());
        args.push(format!("model_reasoning_effort={effort}"));
    }

    // A literal `--` ends option parsing, so a prompt beginning with `-` is never a flag.
    args.push("--".to_owned());

    // Verbatim, safe unescaped because no shell is involved.
    args.push(prompt.to_owned());
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_args_per_shape() {
        type Case<'a> = (
            Option<&'a str>,
            Option<&'a str>,
            Option<&'a str>,
            &'a str,
            Vec<&'a str>,
            Vec<&'a str>,
        );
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
            assert_eq!(build_args(&cfg, prompt, resume, None, None), expected);
        }
    }

    /// A typed agent's schema file rides after the posture, ahead of the optional flags,
    /// on a cold run and after the `resume <id>` positional on a resumed one.
    #[test]
    fn a_reply_schema_file_rides_after_the_posture() {
        let cfg = CodexAgentConfig {
            model: Some("gpt-5.1-codex".into()),
            effort: None,
            session: None,
        };
        let file = Path::new("/scratch/run1/codex-home/reply-schema-00ab.json");
        let thread = "0199a213-81c0-7800-8aa1-bbab2a035a53";
        for resume in [None, Some(thread)] {
            let mut expected = vec!["exec"];
            if let Some(thread) = resume {
                expected.extend(["resume", thread]);
            }
            expected.extend([
                "--json",
                "--sandbox",
                "danger-full-access",
                "-c",
                "approval_policy=never",
                "--skip-git-repo-check",
                "--output-schema",
                "/scratch/run1/codex-home/reply-schema-00ab.json",
                "--model",
                "gpt-5.1-codex",
                "--",
                "find all invalid files",
            ]);
            let args = build_args(&cfg, "find all invalid files", resume, None, Some(file));
            assert_eq!(args, expected, "resume {resume:?}");
        }
    }

    /// The server of an agent's procs rides as two config overrides after the posture, its
    /// path and arguments TOML strings that keep a space, quotes and wide text whole.
    #[test]
    fn a_tool_server_rides_as_two_config_overrides() {
        let cfg = CodexAgentConfig {
            model: Some("gpt-5.1-codex".into()),
            effort: None,
            session: None,
        };
        let mount = ToolMount {
            command: "/home/åsa/bin/afkd \"v2\"".into(),
            args: vec!["tool-proxy".into(), "/tmp/afkd-tools-日本 x/s".into()],
            dir: "/tmp/afkd-tools-日本 x".into(),
            read_only: Vec::new(),
        };
        let file = Path::new("/scratch/run1/codex-home/reply-schema-00ab.json");
        assert_eq!(
            build_args(&cfg, "fix the build", None, Some(&mount), Some(file)),
            [
                "exec",
                "--json",
                "--sandbox",
                "danger-full-access",
                "-c",
                "approval_policy=never",
                "--skip-git-repo-check",
                "-c",
                r#"mcp_servers.afkd.command="/home/åsa/bin/afkd \"v2\"""#,
                "-c",
                r#"mcp_servers.afkd.args=["tool-proxy","/tmp/afkd-tools-日本 x/s"]"#,
                "--output-schema",
                "/scratch/run1/codex-home/reply-schema-00ab.json",
                "--model",
                "gpt-5.1-codex",
                "--",
                "fix the build",
            ]
        );
    }
}
