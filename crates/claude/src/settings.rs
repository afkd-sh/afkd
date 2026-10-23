//! Validate an [`Agent`] shell's generic settings into a typed per-agent Claude
//! configuration (ADR-0006 §3/§4).
//!
//! Pure: no I/O, no process. The worker provider calls [`validate`] once per
//! agent at construction time, so a bad vendor setting becomes a configuration
//! error (with a source line) *before* any run — not a runtime surprise. The
//! recognized keys are `model`, `effort`, `permission_mode`, the `session` key
//! (ADR-0067), and the three tool-permission keys
//! `tools`/`allowed_tools`/`disallowed_tools` (ADR-0013);
//! `worker`, `timeout`, and `skills` are typed shell fields the core owns, never
//! settings (`skills` is a typed core field, ADR-0017 §3, not a vendor key here),
//! and `max_turns` is not a setting (ADR-0006 §7), so naming any of them is an
//! unknown-setting fault here.

use std::path::PathBuf;

use afkd_lang::{Agent, ConfigWarning, SettingsError};

/// The effort levels the `claude` CLI accepts (`--effort`, verified v2.1.168).
pub(crate) const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The Claude models afkd recognizes — a **living list** (the `PY_STDLIB_ALLOWLIST`
/// pattern, no ADR), *not* a hard gate. Its only job is deciding warn-vs-silent for
/// `worker claude { model … }`: unlike `EFFORTS`/`PERMISSION_MODES` (fixed afkd-owned
/// enums that hard-reject an unknown value), an unrecognized model still forwards to
/// `--model` verbatim — the runtime is the final judge of validity/access — so a
/// brand-new model works before this list is updated; it only earns a non-fatal
/// [`ConfigWarning::UnknownModel`]. Checked against claude v2.1.280's baked catalog:
/// every alias (`opus`/`sonnet`/`haiku`/`fable`, plus `opusplan`), every
/// `latest_per_family` id, and the earlier full IDs still in it — newest first within
/// a family, so the substring hint in [`suggest_model`] names the current generation.
/// Update membership as models ship.
pub(crate) const KNOWN_MODELS: &[&str] = &[
    "opus",
    "sonnet",
    "haiku",
    "fable",
    "opusplan",
    "claude-fable-5-1",
    "claude-fable-5",
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-opus-4-8",
    "claude-opus-4-7",
    "claude-opus-4-6",
    "claude-opus-4-5",
    "claude-opus-4-1",
    "claude-sonnet-5",
    "claude-sonnet-4-6",
    "claude-sonnet-4-5",
    "claude-haiku-4-5",
];

/// The permission modes the `claude` CLI accepts (`--permission-mode`, verified
/// v2.1.220).
///
/// `default` is **deliberate**, not a leftover: 2.1.220 renamed that choice to
/// `manual` and dropped `default` from the advertised list, but still accepts it as
/// an undocumented alias for the same posture (both report `permissionMode =
/// default` at `system/init`). Keeping the older spelling costs nothing and keeps
/// every conf already on disk loading — do not tidy it away. afkd never rewrites one
/// into the other; the value forwards verbatim (see [`crate::args::build_args`]).
pub(crate) const PERMISSION_MODES: [&str; 7] = [
    "acceptEdits",
    "auto",
    "bypassPermissions",
    "default",
    "dontAsk",
    "manual",
    "plan",
];

/// The settings keys the Claude worker recognizes; any other key is rejected
/// with a "did you mean …?" hint via [`afkd_lang::SettingsTree::reject_unknown`].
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
    "session",
];

/// The subset of [`ALLOWED_KEYS`] a `worker claude { … }` block may write **more than
/// once**: the three tool-permission lists (ADR-0013), which the block reads as
/// sequences and which therefore concatenate in source order. `model`/`effort`/
/// `permission_mode`/`session` are single-valued, so a second line of one is a fault.
const REPEATABLE_KEYS: &[&str] = &["tools", "allowed_tools", "disallowed_tools"];

/// The subset of [`ALLOWED_KEYS`] this worker reads as a **duration** (ADR-0028
/// amendment): **none**. An agent's `timeout` is a typed core field, never carried in the
/// opaque settings tree, and no Claude flag takes a duration. Declared rather than omitted —
/// the seam is declaration-driven, so "reads no duration" is a thing a provider *says*.
pub const DURATION_KEYS: &[&str] = &[];

/// This worker's full `worker { … }` prop-bag vocabulary — the sorted [`ALLOWED_KEYS`].
/// The one queryable surface tooling needs to prove the grammar highlights every Claude
/// worker key (the VS Code grammar drift guard); a view of the private table, not a copy.
pub fn settings_keys() -> Vec<&'static str> {
    let mut keys = ALLOWED_KEYS.to_vec();
    keys.sort_unstable();
    keys
}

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
    /// The **session key** naming a resumable conversation (ADR-0067; unset when
    /// absent ⇒ a cold session per run, exactly as before). Free text: an
    /// `@{run:thread}` in it is resolved per-run against the claimed unit (one
    /// conversation per unit, resumed each poll), a constant is one durable
    /// conversation forever. The worker folds it into a deterministic session id
    /// (`crate::session`) and tries `--resume` before cold-starting under that id —
    /// afkd never persists a key→id map. Forwarded through the id derivation, never
    /// as a raw `claude` flag.
    pub session: Option<String>,
}

/// Validate `agent`'s settings into a [`ClaudeAgentConfig`], or report the first
/// bad setting as a [`SettingsError`] (key + source line + plain problem).
///
/// Returns any non-fatal [`ConfigWarning`]s alongside the config: today only an
/// unrecognized `model`, which — unlike `effort`/`permission_mode` — is **never** a
/// hard error (the value still forwards to `--model` verbatim, ADR-0006 §3). The
/// warning's `file` is left empty here (the vendor crate has no source path); the
/// wiring seam stamps it (`ConfigWarning::with_source_file`).
pub fn validate(agent: &Agent) -> Result<(ClaudeAgentConfig, Vec<ConfigWarning>), SettingsError> {
    let s = &agent.settings;
    s.reject_unknown(ALLOWED_KEYS, REPEATABLE_KEYS)?;
    let mut warnings = Vec::new();
    // `model` passes through verbatim (unchanged); recognition is *additive* — an
    // unknown value forwards as-is and only pushes a nudge, never short-circuits.
    let model = s.opt_scalar("model").map(str::to_string);
    if let Some(model) = &model {
        if !KNOWN_MODELS.contains(&model.as_str()) {
            warnings.push(ConfigWarning::UnknownModel {
                agent: agent.name.clone(),
                model: model.clone(),
                line: s.line_of("model"),
                suggestion: suggest_model(model),
                file: PathBuf::new(),
            });
        }
    }
    let cfg = ClaudeAgentConfig {
        model,
        // `effort`/`permission_mode` stay hard errors — the `?` short-circuits before
        // the warnings are returned, so a bad one is a `SettingsError`, not a nudge.
        effort: s.opt_member("effort", &EFFORTS, "is not a recognized effort level")?,
        permission_mode: s.opt_member(
            "permission_mode",
            &PERMISSION_MODES,
            "is not a recognized permission mode",
        )?,
        // Tool-permission lists pass through verbatim (ADR-0013 §4): the rule
        // grammar is Claude's to interpret, so we read the list and forward it.
        tools: s.list("tools"),
        allowed_tools: s.list("allowed_tools"),
        disallowed_tools: s.list("disallowed_tools"),
        // The session key forwards verbatim — its `@{run:thread}` (if any) is
        // resolved at run-time by the worker, and the id derivation is the CLI's
        // final judge; nothing to validate here (ADR-0067).
        session: s.opt_scalar("session").map(str::to_string),
    };
    Ok((cfg, warnings))
}

/// The "did you mean …?" hint for an unrecognized model. First a typo-distance match
/// via [`afkd_lang::nearest_keyword`] (catches `opsu → opus`); on `None`, the first
/// [`KNOWN_MODELS`] entry that *contains* the unknown token (catches `opus-4-8 →
/// claude-opus-4-8`, whose edit distance is far beyond the typo bound).
fn suggest_model(unknown: &str) -> Option<String> {
    afkd_lang::nearest_keyword(unknown, KNOWN_MODELS)
        .or_else(|| {
            KNOWN_MODELS
                .iter()
                .copied()
                .find(|model| model.contains(unknown))
        })
        .map(str::to_owned)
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
            // `skills` is a typed core field (ADR-0017 §3), not a vendor setting:
            // the provider never reads it, so it stays empty in these settings tests.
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

    fn at_line(mut entry: SettingsEntry, line: usize) -> SettingsEntry {
        entry.line = line;
        entry
    }

    #[test]
    fn validate_reads_each_setting() {
        let owned = |values: &[&str]| values.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        // An unknown model is never a hard error: it forwards verbatim and warns once,
        // with the agent, the value, its line and the nearest recognized model — a
        // typo by edit distance, else a full ID containing the token, else no guess.
        // `file` stays empty until the wiring seam stamps it.
        let unknown = |model: &str, suggestion: Option<&str>| {
            (
                vec![scalar("model", model)],
                ClaudeAgentConfig {
                    model: Some(model.into()),
                    ..ClaudeAgentConfig::default()
                },
                vec![ConfigWarning::UnknownModel {
                    agent: "a".into(),
                    model: model.into(),
                    line: 7,
                    suggestion: suggestion.map(Into::into),
                    file: PathBuf::new(),
                }],
            )
        };
        let cases: Vec<(Vec<SettingsEntry>, ClaudeAgentConfig, Vec<ConfigWarning>)> = vec![
            (
                vec![
                    scalar("model", "opus"),
                    scalar("effort", "high"),
                    scalar("permission_mode", "acceptEdits"),
                ],
                ClaudeAgentConfig {
                    model: Some("opus".into()),
                    effort: Some("high".into()),
                    permission_mode: Some("acceptEdits".into()),
                    ..ClaudeAgentConfig::default()
                },
                vec![],
            ),
            // The rule grammar (`Bash(git *)`) forwards unparsed (ADR-0013 §4), and a
            // list written on several lines folds into one permission set in source
            // order, silently — the shared accessor every generic list key reads.
            (
                vec![
                    list("tools", &["Read", "Edit", "Bash"], 6),
                    list("allowed_tools", &["Bash(git *)", "Read"], 8),
                    scalar("model", "opus"),
                    list("allowed_tools", &["Edit(src/**)", "Bash(cargo test *)"], 10),
                    scalar("disallowed_tools", "Bash(rm *)"),
                    list("disallowed_tools", &["WebFetch", "WebSearch"], 12),
                ],
                ClaudeAgentConfig {
                    model: Some("opus".into()),
                    tools: owned(&["Read", "Edit", "Bash"]),
                    allowed_tools: owned(&[
                        "Bash(git *)",
                        "Read",
                        "Edit(src/**)",
                        "Bash(cargo test *)",
                    ]),
                    disallowed_tools: owned(&["Bash(rm *)", "WebFetch", "WebSearch"]),
                    ..ClaudeAgentConfig::default()
                },
                vec![],
            ),
            // Its `@{run:thread}`, if any, is the worker's to resolve.
            (
                vec![scalar("session", "digest")],
                ClaudeAgentConfig {
                    session: Some("digest".into()),
                    ..ClaudeAgentConfig::default()
                },
                vec![],
            ),
            (Vec::new(), ClaudeAgentConfig::default(), vec![]),
            unknown("opus-4-8", Some("claude-opus-4-8")),
            unknown("opsu", Some("opus")),
            unknown("gpt-5", None),
        ];
        for (entries, cfg, warnings) in cases {
            assert_eq!(validate(&agent_with(entries)), Ok((cfg, warnings)));
        }
    }

    #[test]
    fn validate_rejects_with_key_and_line() {
        // `skills` and `timeout` are typed `Agent` fields (ADR-0017 §3 / ADR-0006 §3),
        // `worker` is the shell carrying the settings, and `max_turns` left the DSL
        // (ADR-0006 §7): the grammar normally extracts the first three before they
        // arrive, so these rows guard the whitelist itself.
        let unknown = |entry: SettingsEntry| {
            let problem = format!("unknown setting `{}`", entry.key);
            (vec![entry], problem)
        };
        let cases: Vec<(Vec<SettingsEntry>, String)> = vec![
            unknown(list("skills", &["code/review"], 8)),
            unknown(scalar("timeout", "30m")),
            unknown(scalar("max_turns", "12")),
            unknown(scalar("worker", "claude")),
            // `model` is single-valued, so a second line is a load error naming the
            // line to delete — found by cardinality among tool lists that legally
            // repeat, rather than an agent silently running the first model.
            (
                vec![
                    list("allowed_tools", &["Bash(git *)", "Read"], 7),
                    at_line(scalar("model", "opus"), 8),
                    list("allowed_tools", &["Edit(src/**)"], 9),
                    scalar("effort", "high"),
                    at_line(scalar("model", "sonnet"), 11),
                ],
                "setting `model` is set more than once (line 8 already set it); keep one".into(),
            ),
            (
                vec![scalar("effort", "ludicrous")],
                "`ludicrous` is not a recognized effort level".into(),
            ),
            (
                vec![scalar("permission_mode", "yolo")],
                "`yolo` is not a recognized permission mode".into(),
            ),
            (vec![scalar("modle", "opus")], "did you mean `model`".into()),
        ];
        for (entries, problem) in cases {
            let last = entries.last().expect("a row has an entry");
            let (key, line) = (last.key.clone(), last.line);
            let err = validate(&agent_with(entries)).expect_err(&problem);
            assert_eq!((err.key.as_str(), err.line), (key.as_str(), line));
            assert!(err.problem.contains(&problem), "{}", err.problem);
        }
    }
}
