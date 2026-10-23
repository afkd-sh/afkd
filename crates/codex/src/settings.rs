//! Validate an [`Agent`] shell's generic settings into a typed per-agent Codex
//! configuration (ADR-0006 §3/§4).
//!
//! Pure: no I/O, no process. The worker provider calls [`validate`] once per agent
//! at construction time, so a bad vendor setting becomes a configuration error (with
//! a source line) *before* any run. The recognized keys are `model`, `effort`, and
//! the `session` key (ADR-0067); `worker`, `timeout` and `skills` are typed shell
//! fields the core owns (never settings), so naming one here is an unknown-setting
//! fault.
//!
//! Codex has **no** analogue of claude's per-tool rule grammar — its nearest
//! relatives are the sandbox/approval switches afkd fixes in [`crate::args`], since
//! the OS sandbox is the boundary (ADR-0013 §6) — so `tools`/`allowed_tools`/
//! `disallowed_tools`/`permission_mode` are simply not codex keys and fall out as
//! unknown settings with a "did you mean …?" hint.

use afkd_lang::{Agent, SettingsError};

/// The reasoning-effort levels the `codex` CLI accepts (`model_reasoning_effort`,
/// read from its published config schema for 0.147.0).
///
/// Deliberately **not** claude's set: codex adds `minimal` and has no `max`. The two
/// providers own their own enums — a value legal for one is not thereby legal here.
pub(crate) const EFFORTS: [&str; 5] = ["minimal", "low", "medium", "high", "xhigh"];

/// The settings keys the Codex worker recognizes; any other key is rejected with a
/// "did you mean …?" hint via [`afkd_lang::SettingsTree::reject_unknown`].
const ALLOWED_KEYS: &[&str] = &["effort", "model", "session"];

/// The subset of [`ALLOWED_KEYS`] this worker reads as a **duration** (ADR-0028
/// amendment): **none**. An agent's `timeout` is a typed core field, never carried in
/// the opaque settings tree, and no codex flag afkd emits takes a duration. Declared
/// rather than omitted — the seam is declaration-driven, so "reads no duration" is a
/// thing a provider *says*.
pub const DURATION_KEYS: &[&str] = &[];

/// A validated per-agent Codex configuration: the plain values the launcher maps onto
/// `codex exec` flags. Defaults to "no flags" (an unconfigured agent).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexAgentConfig {
    /// Which underlying model the agent uses (`--model`; unset when absent).
    ///
    /// Forwarded **verbatim with no recognition list**: unlike claude, codex gets no
    /// `KNOWN_MODELS` living list here and therefore never raises an unknown-model
    /// warning. The runtime is the final judge of a model name, and a codex model
    /// catalog afkd cannot verify would go stale unnoticed.
    pub model: Option<String>,
    /// Reasoning effort, validated against [`EFFORTS`] (unset when absent). Emitted as
    /// a `-c model_reasoning_effort=<value>` config override, not a flag of its own.
    pub effort: Option<String>,
    /// The **session key** naming a resumable conversation (ADR-0067; unset when
    /// absent ⇒ a cold conversation per run). Free text: an `@{run:thread}` in it is
    /// resolved per-run against the claimed unit (one conversation per unit, resumed
    /// each poll), a constant is one durable conversation forever.
    ///
    /// Codex mints its own thread ids and has no `--session-id`, so — unlike claude's
    /// derivation — the provider **remembers** the key → thread-id mapping in the afkd
    /// home ([`crate::store`]), exactly the provider-owned map ADR-0067 anticipated
    /// (`docs/adr/0067-reusable-agent-sessions.md:92-97`).
    pub session: Option<String>,
}

/// Validate `agent`'s settings into a [`CodexAgentConfig`], or report the first bad
/// setting as a [`SettingsError`] (key + source line + plain problem).
///
/// Unlike the claude provider this raises no [`afkd_lang::ConfigWarning`]: the only
/// warning-class setting there is an unrecognized `model`, and codex forwards a model
/// name with no recognition list at all.
pub fn validate(agent: &Agent) -> Result<CodexAgentConfig, SettingsError> {
    let s = &agent.settings;
    // No key repeats: all three are single-valued, so a second line of one is a fault
    // rather than a silently-dropped repeat.
    s.reject_unknown(ALLOWED_KEYS, &[])?;
    Ok(CodexAgentConfig {
        // The model passes through verbatim — the CLI accepts an open set, and afkd
        // keeps no codex model catalog (see the field doc).
        model: s.opt_scalar("model").map(str::to_string),
        // `effort` is a hard enum: the `?` short-circuits on an unknown level.
        effort: s.opt_member("effort", &EFFORTS, "is not a recognized effort level")?,
        // The session key forwards verbatim — its `@{run:thread}` (if any) is resolved
        // at run-time by the worker (ADR-0067); nothing to validate here.
        session: s.opt_scalar("session").map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};
    use std::time::Duration;

    fn agent_with(entries: Vec<SettingsEntry>) -> Agent {
        Agent {
            name: "a".into(),
            namespace: String::new(),
            line: 1,
            worker_kind: super::super::WORKER_KIND.into(),
            timeout: Duration::from_secs(3600),
            // `skills` is a typed core field (ADR-0017 §3), not a vendor setting.
            skills: Vec::new(),
            settings: SettingsTree::from_entries(entries),
            plugin_settings: Vec::new(),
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
