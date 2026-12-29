//! Maps a validated [`CodexAgentConfig`] and a run's prompt onto the `codex` argument
//! vector. The one place the CLI's spelling lives: the flags come from the vendor's
//! 0.154.0 docs and source, so a correction is a one-line diff here.

use std::path::Path;

use afkd_engine::mcp;
use afkd_engine::tools::ToolMount;

use crate::settings::CodexAgentConfig;

/// The prompt argument that has `codex exec`, resumed or not, read the prompt from stdin to
/// its end (0.154.0 docs and source).
pub(crate) const PROMPT_ON_STDIN: &str = "-";

/// Builds the `codex` argument vector for a run, continuing thread `resume` when `Some`:
/// `codex exec --json --sandbox danger-full-access -c approval_policy=never
/// --skip-git-repo-check [-c mcp_servers.afkd.command=<c> -c mcp_servers.afkd.args=<a>]
/// [--output-schema <file>] [--model <m>] [-c model_reasoning_effort=<e>] [resume <id>] --
/// <prompt>`, where `tools` is the server of the procs the agent may call (reference §7.6)
/// and `schema_file` holds a typed agent's reply schema. A prompt the caller writes to
/// stdin instead is passed as [`PROMPT_ON_STDIN`].
///
/// `resume` is a subcommand of `exec` with options of its own, `--sandbox` not among them,
/// so `resume <id>` comes after every option, just before `--`: codex 0.154.0 parses that
/// order and reaches the rollout lookup. The explicit `--sandbox` still governs the resumed
/// thread: `exec` puts it into the config overrides, and `thread/resume` sends it whenever
/// it was set explicitly.
///
/// `--json` on every run guarantees the `thread.started` line the worker records. The
/// posture flags hand codex's own sandbox and approvals to afkd: `exec` defaults to a
/// read-only sandbox that would stop every edit, nobody can answer an approval prompt,
/// and codex refuses to run outside a git repository. The OS sandbox stays the boundary
/// and the agent's only reach limit, so afkd passes none of codex's `--add-dir`s. With no
/// approvals, the agent calls its procs without a prompt.
pub(crate) fn build_args(
    cfg: &CodexAgentConfig,
    prompt: &str,
    resume: Option<&str>,
    tools: Option<&ToolMount>,
    schema_file: Option<&Path>,
) -> Vec<String> {
    let mut args = vec!["exec".to_owned()];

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

    // The subcommand follows every option of `exec`, and none of its own is given.
    if let Some(thread_id) = resume {
        args.push("resume".to_owned());
        args.push(thread_id.to_owned());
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
        );
        // The posture group every run carries, between `exec` and the optional flags.
        const POSTURE: [&str; 6] = [
            "--json",
            "--sandbox",
            "danger-full-access",
            "-c",
            "approval_policy=never",
            "--skip-git-repo-check",
        ];
        // (model, effort, resume, prompt, the flags between the posture and the resume
        // subcommand). The expected argv is exact, which also forbids an `--ephemeral`
        // (it would delete the rollout a later `resume` needs) and an `--add-dir` (afkd
        // passes none; reach is the OS sandbox alone).
        let thread = "0199a213-81c0-7800-8aa1-bbab2a035a53";
        // A prompt a naive vector would let the option parser eat: a leading `-`,
        // several lines, wide text. It stays the last element, byte for byte.
        let adversarial = "--not-a-flag\nfix the デプロイ job\n  keep it small";
        let cases: Vec<Case<'_>> = vec![
            (None, None, None, "do the thing", vec![]),
            (
                Some("gpt-5.1-codex"),
                Some("high"),
                None,
                "review the diff",
                vec![
                    "--model",
                    "gpt-5.1-codex",
                    "-c",
                    "model_reasoning_effort=high",
                ],
            ),
            // `resume <id>` follows every option, just before `--`.
            (
                Some("gpt-5.1-codex"),
                None,
                Some(thread),
                "go on",
                vec!["--model", "gpt-5.1-codex"],
            ),
            (
                None,
                Some("minimal"),
                None,
                adversarial,
                vec!["-c", "model_reasoning_effort=minimal"],
            ),
        ];
        for (model, effort, resume, prompt, flags) in cases {
            let cfg = CodexAgentConfig {
                model: model.map(Into::into),
                effort: effort.map(Into::into),
                session: None,
            };
            let mut expected = vec!["exec"];
            expected.extend(POSTURE);
            expected.extend(flags);
            if let Some(thread) = resume {
                expected.extend(["resume", thread]);
            }
            expected.extend(["--", prompt]);
            assert_eq!(build_args(&cfg, prompt, resume, None, None), expected);
        }
    }

    /// A typed agent's schema file rides after the posture, ahead of the optional flags,
    /// on a cold run and on a resumed one, whose `resume <id>` comes just before `--`.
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
            let mut expected = vec![
                "exec",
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
            ];
            if let Some(thread) = resume {
                expected.extend(["resume", thread]);
            }
            expected.extend(["--", "find all invalid files"]);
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

    /// A resume argv passes the real CLI's parser and reaches the rollout lookup, which
    /// misses in an empty home. Asserts only where `codex` is installed.
    #[test]
    fn probe_resume_argv_parses_on_the_real_cli() {
        use std::process::Command;

        if Command::new("codex").arg("--version").output().is_err() {
            eprintln!("skipped: no `codex` on PATH to parse the argv");
            return;
        }
        let home = tempfile::tempdir().expect("a temp home");
        let cwd = tempfile::tempdir().expect("a temp cwd");
        let cfg = CodexAgentConfig::default();
        let thread = "0199a213-81c0-7800-8aa1-bbab2a035a53";
        let args = build_args(&cfg, "go on", Some(thread), None, None);
        let output = Command::new("codex")
            .args(&args)
            .env("CODEX_HOME", home.path())
            .current_dir(cwd.path())
            .output()
            .expect("codex runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_ne!(
            output.status.code(),
            Some(2),
            "the parser refused: {stderr}"
        );
        assert!(
            !stderr.contains("unexpected argument"),
            "the parser refused: {stderr}"
        );
        assert!(
            stderr.contains("no rollout found for thread id"),
            "the argv did not reach the rollout lookup: {stderr}"
        );
    }

    /// The agent kinds this crate declares, read from its own manifest: the only kind a
    /// load in these tests knows.
    static KINDS: std::sync::LazyLock<Vec<afkd_lang::agent::AgentDecl>> =
        std::sync::LazyLock::new(|| {
            vec![afkd_lang::manifest::read_agent(crate::MANIFEST)
                .expect("the crate's agent manifest reads")]
        });

    /// A host that declares codex, installs no plugin, and resolves every skill.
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
    /// `codex.agent(effort=High)` is loaded against this crate's manifest, validated, and
    /// launched with `-c model_reasoning_effort=high`.
    #[test]
    fn an_ada_case_member_launches_with_the_clis_own_spelling() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let entry = dir.path().join("daemon.afk");
        std::fs::write(
            &entry,
            "import \"afkd\"; import \"svc:manual\"; import \"ai:codex\"\n\n\
             go :: service(manual) {\n  jail unconfined\n  on_run proc(run: afkd.Run) {\n    \
             writer := codex.agent(effort=High)\n    \
             _ = ask writer(\"ship it\")\n  }\n}\n",
        )
        .expect("write the config");
        let env = |_: &str| None;
        let outcome = afkd_lang::load_config_from(
            afkd_lang::Tree::Disk,
            &entry,
            &afkd_lang::ConfigOptions {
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
        let args = build_args(&cfg, "ship it", None, None, None);
        let at = args
            .iter()
            .position(|arg| arg == "model_reasoning_effort=high")
            .unwrap_or_else(|| panic!("no reasoning effort override: {args:?}"));
        assert_eq!(args[at - 1], "-c", "{args:?}");
    }
}
