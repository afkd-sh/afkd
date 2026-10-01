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

use afkd_config::{Agent, SettingsError, SettingsTree};

/// The reasoning-effort levels the `codex` CLI accepts (`model_reasoning_effort`,
/// read from its published config schema for 0.147.0).
///
/// Deliberately **not** claude's set: codex adds `minimal` and has no `max`. The two
/// providers own their own enums — a value legal for one is not thereby legal here.
pub(crate) const EFFORTS: [&str; 5] = ["minimal", "low", "medium", "high", "xhigh"];

/// The settings keys the Codex worker recognizes; any other key is rejected with a
/// "did you mean …?" hint via [`SettingsTree::reject_unknown`].
const ALLOWED_KEYS: &[&str] = &["effort", "model", "session"];

/// The subset of [`ALLOWED_KEYS`] a `worker codex { … }` block may write **more than
/// once**: **none**. All three keys are single-valued, so a repeat is a fault rather
/// than a silently-dropped second line. Declared rather than inlined at the call site —
/// like [`DURATION_KEYS`], "repeats nothing" is a thing a provider *says*.
const REPEATABLE_KEYS: &[&str] = &[];

/// The subset of [`ALLOWED_KEYS`] this worker reads as a **duration** (ADR-0028
/// amendment): **none**. An agent's `timeout` is a typed core field, never carried in
/// the opaque settings tree, and no codex flag afkd emits takes a duration. Declared
/// rather than omitted — the seam is declaration-driven, so "reads no duration" is a
/// thing a provider *says*.
pub const DURATION_KEYS: &[&str] = &[];

/// This worker's full `worker { … }` prop-bag vocabulary — the sorted
/// [`ALLOWED_KEYS`]. The one queryable surface tooling needs to prove the grammar
/// highlights every Codex worker key (the VS Code grammar drift guard); a view of the
/// private table, not a copy.
pub fn settings_keys() -> Vec<&'static str> {
    let mut keys = ALLOWED_KEYS.to_vec();
    keys.sort_unstable();
    keys
}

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
/// Unlike the claude provider this raises no [`afkd_config::ConfigWarning`]: the only
/// warning-class setting there is an unrecognized `model`, and codex forwards a model
/// name with no recognition list at all.
pub fn validate(agent: &Agent) -> Result<CodexAgentConfig, SettingsError> {
    let s = &agent.settings;
    s.reject_unknown(ALLOWED_KEYS, REPEATABLE_KEYS)?;
    Ok(CodexAgentConfig {
        // The model passes through verbatim — the CLI accepts an open set, and afkd
        // keeps no codex model catalog (see the field doc).
        model: s.opt_scalar("model").map(str::to_string),
        // `effort` is a hard enum: the `?` short-circuits on an unknown level.
        effort: validate_member(s, "effort", &EFFORTS, "is not a recognized effort level")?,
        // The session key forwards verbatim — its `@{run:thread}` (if any) is resolved
        // at run-time by the worker (ADR-0067); nothing to validate here.
        session: s.opt_scalar("session").map(str::to_string),
    })
}

/// Read an optional scalar setting and require it (when present) to be one of
/// `allowed`, attaching the setting's source line to a rejection.
fn validate_member(
    s: &SettingsTree,
    key: &str,
    allowed: &[&str],
    problem_suffix: &str,
) -> Result<Option<String>, SettingsError> {
    match s.opt_scalar(key) {
        None => Ok(None),
        Some(value) if allowed.contains(&value) => Ok(Some(value.to_string())),
        Some(value) => Err(SettingsError {
            key: key.to_string(),
            line: s.line_of(key),
            problem: format!("`{value}` {problem_suffix}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use afkd_config::{SettingsEntry, SettingsValue};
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
    fn reads_model_effort_and_session() {
        let agent = agent_with(vec![
            scalar("model", "gpt-5.1-codex"),
            scalar("effort", "high"),
            scalar("session", "@{run:thread}"),
        ]);
        let cfg = validate(&agent).expect("valid");
        assert_eq!(cfg.model.as_deref(), Some("gpt-5.1-codex"));
        assert_eq!(cfg.effort.as_deref(), Some("high"));
        assert_eq!(cfg.session.as_deref(), Some("@{run:thread}"));
    }

    #[test]
    fn an_unrecognized_model_still_loads_verbatim() {
        // D2: no `KNOWN_MODELS` for codex — any model name loads silently and forwards
        // as written, so a model that shipped after afkd works with no release.
        for model in ["gpt-5.1-codex", "o4-mini", "some-future-model"] {
            let cfg = validate(&agent_with(vec![scalar("model", model)])).expect("valid");
            assert_eq!(cfg.model.as_deref(), Some(model));
        }
    }

    #[test]
    fn rejects_an_unrecognized_effort_with_its_line() {
        // `effort` is a closed enum, and it is codex's — `minimal` is legal here and is
        // NOT a claude level, `max` is a claude level and is NOT legal here.
        let cfg = validate(&agent_with(vec![scalar("effort", "minimal")])).expect("valid");
        assert_eq!(cfg.effort.as_deref(), Some("minimal"));
        let err = validate(&agent_with(vec![scalar("effort", "max")])).unwrap_err();
        assert_eq!(err.key, "effort");
        assert_eq!(err.line, 7);
        assert!(
            err.problem.contains("is not a recognized effort level"),
            "{}",
            err.problem
        );
        let err = validate(&agent_with(vec![scalar("effort", "ludicrous")])).unwrap_err();
        assert_eq!(err.key, "effort");
    }

    #[test]
    fn core_field_keys_are_unknown_vendor_settings() {
        // `skills`/`timeout` are typed `Agent` fields, `worker` is the shell carrying
        // the settings, and `max_turns` left the DSL entirely (ADR-0006 §7). Each
        // reaching the settings tree is an unknown-setting fault — the guard on the
        // whitelist itself.
        for entry in [
            list("skills", &["code/review"], 8),
            scalar("timeout", "30m"),
            scalar("max_turns", "12"),
            scalar("worker", "codex"),
        ] {
            let key = entry.key.clone();
            let Err(err) = validate(&agent_with(vec![entry])) else {
                panic!("`{key}` must not be a recognized vendor setting");
            };
            assert_eq!(err.key, key);
            assert!(
                err.problem.contains("unknown setting"),
                "`{key}`: {}",
                err.problem
            );
        }
    }

    #[test]
    fn claude_only_keys_are_unknown_here() {
        for key in [
            "permission_mode",
            "tools",
            "allowed_tools",
            "disallowed_tools",
        ] {
            let Err(err) = validate(&agent_with(vec![scalar(key, "Read")])) else {
                panic!("`{key}` must not be a codex setting");
            };
            assert_eq!(err.key, key);
            assert!(
                err.problem.contains("unknown setting"),
                "`{key}`: {}",
                err.problem
            );
        }
    }

    #[test]
    fn unknown_setting_is_rejected_with_a_hint() {
        let err = validate(&agent_with(vec![scalar("modle", "gpt-5.1-codex")])).unwrap_err();
        assert_eq!(err.key, "modle");
        assert!(
            err.problem.contains("did you mean `model`"),
            "{}",
            err.problem
        );
    }

    #[test]
    fn absent_optionals_default_to_none() {
        let cfg = validate(&agent_with(Vec::new())).expect("valid");
        assert_eq!(cfg, CodexAgentConfig::default());
    }

    #[test]
    fn settings_keys_are_sorted_and_complete() {
        assert_eq!(settings_keys(), vec!["effort", "model", "session"]);
        assert!(DURATION_KEYS.is_empty(), "codex reads no duration setting");
    }
}
