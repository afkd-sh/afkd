//! Validates an [`Agent`]'s generic settings into a typed Codex configuration, once per
//! agent at construction. The keys are `model`, `effort` and `session`. Codex has no
//! per-tool rule grammar, its sandbox and approval switches being fixed in
//! [`crate::args`], so claude's tool keys fall out as unknown settings with a hint.

use afkd_lang::{Agent, SettingsError};

/// The reasoning-effort levels the `codex` CLI accepts (its 0.147.0 config schema). Not
/// claude's set: codex adds `minimal` and has no `max`.
pub(crate) const EFFORTS: [&str; 5] = ["minimal", "low", "medium", "high", "xhigh"];

/// The settings keys the Codex worker recognizes; any other is rejected with a hint.
const ALLOWED_KEYS: &[&str] = &["effort", "model", "session"];

/// The keys this worker reads as a duration: none, declared since the seam is
/// declaration-driven.
pub const DURATION_KEYS: &[&str] = &[];

/// A validated per-agent Codex configuration; the default is no flags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexAgentConfig {
    /// Which model the agent uses (`--model`), forwarded verbatim with no recognition list:
    /// a codex catalog afkd cannot verify would go stale unnoticed.
    pub model: Option<String>,
    /// Reasoning effort, one of [`EFFORTS`], emitted as `-c model_reasoning_effort=<value>`.
    pub effort: Option<String>,
    /// The session key naming a resumable conversation, or `None` for a cold one per run. An
    /// `@{run:thread}` in it resolves per run against the claimed unit. Codex mints its own
    /// thread ids, so the provider remembers the key → id map ([`crate::store`]).
    pub session: Option<String>,
}

/// Validates `agent`'s settings into a [`CodexAgentConfig`], or reports the first bad
/// setting. No warnings: codex keeps no model list.
///
/// # Errors
///
/// Returns the [`SettingsError`] of the first bad setting.
pub fn validate(agent: &Agent) -> Result<CodexAgentConfig, SettingsError> {
    let s = &agent.settings;
    // All three keys are single-valued, so a repeat is a fault.
    s.reject_unknown(ALLOWED_KEYS, &[])?;
    Ok(CodexAgentConfig {
        model: s.opt_scalar("model").map(str::to_owned),
        effort: s.opt_member("effort", &EFFORTS, "is not a recognized effort level")?,
        // Forwarded verbatim; its `@{run:thread}` resolves at run time.
        session: s.opt_scalar("session").map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};
    use std::path::PathBuf;
    use std::time::Duration;

    fn agent_with(entries: Vec<SettingsEntry>) -> Agent {
        Agent {
            name: "a".into(),
            namespace: String::new(),
            line: 1,
            file: PathBuf::new(),
            worker_kind: super::super::WORKER_KIND.into(),
            timeout: Duration::from_secs(3600),
            // `skills` is a typed core field (ADR-0017 §3), not a vendor setting.
            skills: Vec::new(),
            settings: SettingsTree::from_entries(entries),
            plugin_settings: Vec::new(),
            reply: None,
        }
    }

    fn scalar(key: &str, value: &str) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 7,
            value: Some(SettingsValue::Scalar(value.into())),
            block: None,
        }
    }

    fn list(key: &str, values: &[&str], line: usize) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line,
            value: Some(SettingsValue::List(
                values.iter().map(|v| (*v).into()).collect(),
            )),
            block: None,
        }
    }

    #[test]
    fn validate_reads_each_setting() {
        let cases: Vec<(Vec<SettingsEntry>, CodexAgentConfig)> = vec![
            (
                vec![
                    scalar("model", "gpt-5.1-codex"),
                    scalar("effort", "high"),
                    scalar("session", "@{run:thread}"),
                ],
                CodexAgentConfig {
                    model: Some("gpt-5.1-codex".into()),
                    effort: Some("high".into()),
                    session: Some("@{run:thread}".into()),
                },
            ),
            // No `KNOWN_MODELS` for codex: any model name loads silently and forwards
            // as written, so a model that shipped after afkd works with no release.
            (
                vec![scalar("model", "some-future-model")],
                CodexAgentConfig {
                    model: Some("some-future-model".into()),
                    ..CodexAgentConfig::default()
                },
            ),
            // `effort` is codex's own enum: `minimal` is legal here and not a claude
            // level.
            (
                vec![scalar("effort", "minimal")],
                CodexAgentConfig {
                    effort: Some("minimal".into()),
                    ..CodexAgentConfig::default()
                },
            ),
            (Vec::new(), CodexAgentConfig::default()),
        ];
        for (entries, expected) in cases {
            assert_eq!(validate(&agent_with(entries)), Ok(expected));
        }
    }

    #[test]
    fn validate_rejects_with_key_and_line() {
        // (the one bad entry, what the problem says). `max` is a claude level and not
        // a codex one. `skills`/`timeout` are typed `Agent` fields, `worker` is the
        // shell carrying the settings, and `max_turns` left the DSL (ADR-0006 §7).
        // Codex has no per-tool rule grammar and no permission mode, so the four
        // claude-only keys are unknown here too.
        let cases = [
            (scalar("effort", "max"), "is not a recognized effort level"),
            (
                list("skills", &["code/review"], 8),
                "unknown setting `skills`",
            ),
            (scalar("timeout", "30m"), "unknown setting `timeout`"),
            (scalar("max_turns", "12"), "unknown setting `max_turns`"),
            (scalar("worker", "codex"), "unknown setting `worker`"),
            (
                scalar("permission_mode", "Read"),
                "unknown setting `permission_mode`",
            ),
            (scalar("tools", "Read"), "unknown setting `tools`"),
            (
                scalar("allowed_tools", "Read"),
                "unknown setting `allowed_tools`",
            ),
            (
                scalar("disallowed_tools", "Read"),
                "unknown setting `disallowed_tools`",
            ),
            (scalar("modle", "gpt-5.1-codex"), "did you mean `model`"),
        ];
        for (entry, problem) in cases {
            let (key, line) = (entry.key.clone(), entry.line);
            let err = validate(&agent_with(vec![entry])).expect_err(&key);
            assert_eq!((err.key.as_str(), err.line), (key.as_str(), line));
            assert!(err.problem.contains(problem), "`{key}`: {}", err.problem);
        }
    }
}
