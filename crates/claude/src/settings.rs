//! Validate an [`Agent`] shell's generic settings into a typed per-agent Claude
//! configuration (ADR-0006 §3/§4).
//!
//! Pure: no I/O, no process. The worker provider calls [`validate`] once per
//! agent at construction time, so a bad vendor setting becomes a configuration
//! error (with a source line) *before* any run — not a runtime surprise. The
//! recognized keys are `model`, `effort`, `permission_mode`, and the three
//! tool-permission keys `tools`/`allowed_tools`/`disallowed_tools` (ADR-0013);
//! `worker`, `timeout`, and `skills` are typed shell fields the core owns, never
//! settings (ADR-0017 §3 promoted `skills` out of the vendor settings, so it is no
//! longer a vendor key here), and `max_turns` is gone (ADR-0006 §7), so naming any
//! of them is an unknown-setting fault here.

use afkd_config::{Agent, SettingsError, SettingsTree};

/// The effort levels the `claude` CLI accepts (`--effort`, verified v2.1.168).
pub(crate) const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The permission modes the `claude` CLI accepts (`--permission-mode`).
pub(crate) const PERMISSION_MODES: [&str; 6] = [
    "acceptEdits",
    "auto",
    "bypassPermissions",
    "default",
    "dontAsk",
    "plan",
];

/// The settings keys the Claude worker recognizes; any other key is rejected
/// with a "did you mean …?" hint via [`SettingsTree::reject_unknown`].
///
/// `tools`/`allowed_tools`/`disallowed_tools` (ADR-0013) are the tool-permission
/// keys: only the *names* are validated here (recognized vs. unknown). Their
/// list *values* — Claude permission rules such as `"Bash(git *)"` — are never
/// parsed or validated; an invalid rule is Claude's to reject (ADR-0013 §4).
const ALLOWED_KEYS: &[&str] = &[
    "model",
    "effort",
    "permission_mode",
    "tools",
    "allowed_tools",
    "disallowed_tools",
];

/// A validated per-agent Claude configuration: the plain values the launcher
/// maps onto `claude` flags. Defaults to "no flags" (an unconfigured agent).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeAgentConfig {
    /// Which underlying model the agent uses (unset when absent).
    pub model: Option<String>,
    /// Effort/thoroughness level, validated against `EFFORTS` (unset when absent).
    pub effort: Option<String>,
    /// Permission mode, validated against `PERMISSION_MODES` (unset when absent).
    pub permission_mode: Option<String>,
    /// The tool *universe* the agent loads at all (`--tools`; empty when absent).
    ///
    /// Removing a tool here means the agent never sees it — a smaller surface,
    /// not merely "it would be denied" (ADR-0013 §1). Entries forward verbatim.
    ///
    /// Caveat (ADR-0013 §6): this is **scoping, not confinement.** Tool
    /// permissions are enforced by the Claude runtime on itself and merge with
    /// `settings.json` `permissions`; afkd only sets the flags. The OS sandbox
    /// (ADR-0008/0011) remains the security boundary — do not read an allowlist
    /// as a guarantee.
    pub tools: Vec<String>,
    /// Permission *rules* that auto-approve a tool without prompting
    /// (`--allowed-tools`; empty when absent). Rules forward verbatim, e.g.
    /// `"Bash(git *)"` — afkd never parses the grammar (ADR-0013 §4).
    ///
    /// Caveat (ADR-0013 §6): under `-p` (afkd spawns `claude` non-interactively,
    /// ADR-0005) there is no human to answer a permission prompt, so
    /// `allowed_tools` is what actually *enables* a capability in unattended mode
    /// — a tool matching neither `allowed_tools` nor `disallowed_tools` does not
    /// prompt and, per `permission_mode`, effectively stalls or is denied. Reason
    /// about this together with `permission_mode`.
    pub allowed_tools: Vec<String>,
    /// Permission *rules* that block a tool (`--disallowed-tools`; empty when
    /// absent). Deny wins over allow (ADR-0013 §1). Rules forward verbatim, the
    /// same Claude grammar as `allowed_tools`; afkd never parses them.
    pub disallowed_tools: Vec<String>,
}

/// Validate `agent`'s settings into a [`ClaudeAgentConfig`], or report the first
/// bad setting as a [`SettingsError`] (key + source line + plain problem).
pub fn validate(agent: &Agent) -> Result<ClaudeAgentConfig, SettingsError> {
    let s = &agent.settings;
    s.reject_unknown(ALLOWED_KEYS)?;
    Ok(ClaudeAgentConfig {
        model: s.opt_scalar("model").map(str::to_string),
        effort: validate_member(s, "effort", &EFFORTS, "is not a recognized effort level")?,
        permission_mode: validate_member(
            s,
            "permission_mode",
            &PERMISSION_MODES,
            "is not a recognized permission mode",
        )?,
        // Tool-permission lists pass through verbatim (ADR-0013 §4): the rule
        // grammar is Claude's to interpret, so we read the list and forward it.
        tools: s.list("tools"),
        allowed_tools: s.list("allowed_tools"),
        disallowed_tools: s.list("disallowed_tools"),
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
            line: line_of(s, key),
            problem: format!("`{value}` {problem_suffix}"),
        }),
    }
}

/// The source line a setting key appears on (`0` when absent).
fn line_of(s: &SettingsTree, key: &str) -> usize {
    s.entries()
        .iter()
        .find(|e| e.key == key)
        .map(|e| e.line)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_config::{SettingsEntry, SettingsValue};
    use std::time::Duration;

    fn agent_with(entries: Vec<SettingsEntry>) -> Agent {
        Agent {
            name: "a".into(),
            line: 1,
            worker_kind: super::super::WORKER_KIND.into(),
            timeout: Duration::from_secs(3600),
            // `skills` is a typed core field now (ADR-0017 §3), not a vendor setting:
            // the provider never reads it, so it stays empty in these settings tests.
            skills: Vec::new(),
            settings: SettingsTree::from_entries(entries),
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
    fn reads_model_effort_and_permission() {
        let agent = agent_with(vec![
            scalar("model", "opus"),
            scalar("effort", "high"),
            scalar("permission_mode", "acceptEdits"),
        ]);
        let cfg = validate(&agent).expect("valid");
        assert_eq!(cfg.model.as_deref(), Some("opus"));
        assert_eq!(cfg.effort.as_deref(), Some("high"));
        assert_eq!(cfg.permission_mode.as_deref(), Some("acceptEdits"));
    }

    #[test]
    fn skills_is_no_longer_a_vendor_key() {
        // ADR-0017 §3: `skills` is promoted to the typed core `Agent.skills` field
        // and dropped from this provider's whitelist — so a `skills` entry reaching
        // the settings tree is now an unknown vendor key (the grammar normally
        // extracts it before it ever arrives here; this guards the whitelist).
        let err = validate(&agent_with(vec![list("skills", &["code/review"], 8)])).unwrap_err();
        assert_eq!(err.key, "skills");
        assert!(err.problem.contains("unknown setting"), "{}", err.problem);
    }

    #[test]
    fn reads_tool_permission_lists_verbatim() {
        // The rule grammar (`Bash(git *)`) is forwarded unparsed (ADR-0013 §4):
        // only key names are validated, never the rule values.
        let agent = agent_with(vec![
            list("tools", &["Read", "Edit", "Bash"], 8),
            list("allowed_tools", &["Bash(git *)", "Bash(cargo *)"], 9),
            list("disallowed_tools", &["Bash(rm *)", "WebFetch"], 10),
        ]);
        let cfg = validate(&agent).expect("valid");
        assert_eq!(cfg.tools, vec!["Read", "Edit", "Bash"]);
        assert_eq!(cfg.allowed_tools, vec!["Bash(git *)", "Bash(cargo *)"]);
        assert_eq!(cfg.disallowed_tools, vec!["Bash(rm *)", "WebFetch"]);
    }

    #[test]
    fn absent_tool_permission_lists_default_to_empty() {
        let cfg = validate(&agent_with(Vec::new())).expect("valid");
        assert!(cfg.tools.is_empty());
        assert!(cfg.allowed_tools.is_empty());
        assert!(cfg.disallowed_tools.is_empty());
    }

    #[test]
    fn absent_optionals_default_to_none() {
        let cfg = validate(&agent_with(Vec::new())).expect("valid");
        assert_eq!(cfg, ClaudeAgentConfig::default());
    }

    #[test]
    fn unrecognized_effort_and_permission_are_rejected_with_their_line() {
        let err = validate(&agent_with(vec![scalar("effort", "ludicrous")])).unwrap_err();
        assert_eq!(err.key, "effort");
        assert_eq!(err.line, 7);
        let err = validate(&agent_with(vec![scalar("permission_mode", "yolo")])).unwrap_err();
        assert_eq!(err.key, "permission_mode");
    }

    #[test]
    fn unknown_setting_is_rejected_with_a_hint() {
        let err = validate(&agent_with(vec![scalar("modle", "opus")])).unwrap_err();
        assert_eq!(err.key, "modle");
        assert!(
            err.problem.contains("did you mean `model`"),
            "{}",
            err.problem
        );
    }
}
