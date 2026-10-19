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

use afkd_lang::{Agent, ConfigWarning, SettingsError, SettingsTree};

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

    use afkd_lang::{SettingsEntry, SettingsValue};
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

    #[test]
    fn reads_model_effort_and_permission() {
        let agent = agent_with(vec![
            scalar("model", "opus"),
            scalar("effort", "high"),
            scalar("permission_mode", "acceptEdits"),
        ]);
        let (cfg, warnings) = validate(&agent).expect("valid");
        assert_eq!(cfg.model.as_deref(), Some("opus"));
        assert_eq!(cfg.effort.as_deref(), Some("high"));
        assert_eq!(cfg.permission_mode.as_deref(), Some("acceptEdits"));
        assert!(warnings.is_empty(), "a recognized model is silent");
    }

    #[test]
    fn manual_and_default_permission_modes_both_load_verbatim() {
        // claude 2.1.220 renamed the `default` choice to `manual` and kept `default`
        // as an undocumented alias, so both spellings must load — and each must read
        // back as itself: afkd forwards the string, it does not canonicalize one into
        // the other (the CLI is the judge of what the string means).
        for mode in ["manual", "default"] {
            let agent = agent_with(vec![scalar("permission_mode", mode)]);
            let (cfg, warnings) = validate(&agent).unwrap_or_else(|err| {
                panic!("`permission_mode {mode}` must load: {}", err.problem)
            });
            assert_eq!(cfg.permission_mode.as_deref(), Some(mode));
            assert!(warnings.is_empty(), "`{mode}` is silent, not deprecated");
        }
    }

    #[test]
    fn core_field_keys_are_unknown_vendor_settings() {
        // The module doc names four keys that are the **core's**, not this vendor's:
        // `skills` and `timeout` are typed `Agent` fields (ADR-0017 §3 / ADR-0006
        // §3), `worker` is the shell that carries the settings, and `max_turns` left
        // the DSL entirely (ADR-0006 §7). Each reaching the settings tree is an
        // unknown-setting fault — the grammar normally extracts the first three
        // before they ever arrive here, so this is the guard on the whitelist
        // itself. Only `skills` was covered; a `timeout` quietly admitted to
        // `ALLOWED_KEYS` would have gone unnoticed, and it is the one an author is
        // most likely to write inside the `worker` block by mistake.
        for entry in [
            list("skills", &["code/review"], 8),
            scalar("timeout", "30m"),
            scalar("max_turns", "12"),
            scalar("worker", "claude"),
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
    fn reads_tool_permission_lists_verbatim() {
        // The rule grammar (`Bash(git *)`) is forwarded unparsed (ADR-0013 §4):
        // only key names are validated, never the rule values.
        let agent = agent_with(vec![
            list("tools", &["Read", "Edit", "Bash"], 8),
            list("allowed_tools", &["Bash(git *)", "Bash(cargo *)"], 9),
            list("disallowed_tools", &["Bash(rm *)", "WebFetch"], 10),
        ]);
        let (cfg, _warnings) = validate(&agent).expect("valid");
        assert_eq!(cfg.tools, vec!["Read", "Edit", "Bash"]);
        assert_eq!(cfg.allowed_tools, vec!["Bash(git *)", "Bash(cargo *)"]);
        assert_eq!(cfg.disallowed_tools, vec!["Bash(rm *)", "WebFetch"]);
    }

    /// A tool-permission list written on **several lines** folds into one
    /// permission set, in source order — the same rule as a trigger's `paths` or a
    /// sandbox's `read_write`, since every generic list key reads through the one
    /// shared accessor. No warning, no unknown-setting fault for the repeat.
    #[test]
    fn a_repeated_tool_list_folds_into_one_permission_set() {
        let agent = agent_with(vec![
            list("allowed_tools", &["Bash(git *)", "Read"], 8),
            scalar("model", "opus"),
            list("allowed_tools", &["Edit(src/**)", "Bash(cargo test *)"], 10),
            scalar("disallowed_tools", "Bash(rm *)"),
            list("disallowed_tools", &["WebFetch", "WebSearch"], 12),
        ]);
        let (cfg, warnings) = validate(&agent).expect("valid");
        assert_eq!(
            cfg.allowed_tools,
            vec!["Bash(git *)", "Read", "Edit(src/**)", "Bash(cargo test *)"]
        );
        assert_eq!(
            cfg.disallowed_tools,
            vec!["Bash(rm *)", "WebFetch", "WebSearch"]
        );
        // A key written once in the same block is untouched by the fold.
        assert!(cfg.tools.is_empty());
        assert!(
            warnings.is_empty(),
            "a repeated list key is silent: {warnings:?}"
        );
    }

    /// The other side of the same rule: `model` is single-valued and therefore not
    /// in [`REPEATABLE_KEYS`], so a second `model` line is a load error naming the
    /// key, the line to delete, and the line that already set it — rather than an
    /// agent that silently runs the first model. Written among the tool lists that
    /// legally repeat, so the fault has to be found by cardinality, not by position.
    #[test]
    fn a_repeated_model_is_rejected() {
        let mut first = scalar("model", "opus");
        first.line = 8;
        let mut second = scalar("model", "sonnet");
        second.line = 11;
        let err = validate(&agent_with(vec![
            list("allowed_tools", &["Bash(git *)", "Read"], 7),
            first,
            list("allowed_tools", &["Edit(src/**)"], 9),
            scalar("effort", "high"),
            second,
        ]))
        .expect_err("a repeated model is a load error");
        assert_eq!(err.key, "model");
        assert_eq!(err.line, 11, "the repeat's line — the one to delete");
        assert_eq!(
            err.problem,
            "setting `model` is set more than once (line 8 already set it); keep one"
        );
    }

    #[test]
    fn reads_the_session_key_as_a_scalar() {
        // A `session "<key>"` scalar reads to `Some(<key>)` verbatim (its
        // `@{run:thread}` is resolved later, by the worker); absent ⇒ `None`.
        let (cfg, warnings) =
            validate(&agent_with(vec![scalar("session", "digest")])).expect("valid");
        assert_eq!(cfg.session.as_deref(), Some("digest"));
        assert!(warnings.is_empty(), "a session key is silent");
        let (cfg, _) = validate(&agent_with(Vec::new())).expect("valid");
        assert_eq!(cfg.session, None, "absent ⇒ cold, no session key");
    }

    #[test]
    fn absent_optionals_default_to_none() {
        let (cfg, warnings) = validate(&agent_with(Vec::new())).expect("valid");
        assert_eq!(cfg, ClaudeAgentConfig::default());
        assert!(warnings.is_empty());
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

    #[test]
    fn recognized_models_load_silently() {
        // Every alias and full ID in `KNOWN_MODELS` passes through with no warning —
        // incl. `opusplan`, and `fable` alongside both of its full IDs (the 2.1.280
        // catalog aliases `fable` to `claude-fable-5-1`), and both 5.x opus IDs.
        for model in [
            "opus",
            "opusplan",
            "fable",
            "claude-fable-5",
            "claude-fable-5-1",
            "claude-opus-5",
            "claude-opus-5-5",
        ] {
            let (cfg, warnings) =
                validate(&agent_with(vec![scalar("model", model)])).expect("valid");
            assert_eq!(cfg.model.as_deref(), Some(model));
            assert!(warnings.is_empty(), "`{model}` must be silent");
        }
    }

    #[test]
    fn unrecognized_model_warns_but_still_forwards_verbatim() {
        // The key requirement: an unknown model is NEVER a hard error — it forwards to
        // `--model` verbatim and produces exactly one `UnknownModel` warning carrying the
        // agent, the value, and the setting's source line (`file` empty until stamped).
        for model in ["opus-4-8", "gpt-5", "opsu"] {
            let (cfg, warnings) =
                validate(&agent_with(vec![scalar("model", model)])).expect("still valid");
            assert_eq!(
                cfg.model.as_deref(),
                Some(model),
                "`{model}` forwards verbatim"
            );
            assert_eq!(warnings.len(), 1, "`{model}` warns exactly once");
            let ConfigWarning::UnknownModel {
                agent,
                model: warned,
                line,
                file,
                ..
            } = &warnings[0]
            else {
                panic!("expected UnknownModel, got {:?}", warnings[0]);
            };
            assert_eq!(agent, "a");
            assert_eq!(warned, model);
            assert_eq!(*line, 7);
            assert!(
                file.as_os_str().is_empty(),
                "the vendor crate leaves `file` empty"
            );
        }
    }

    #[test]
    fn suggest_model_prefers_typo_then_substring() {
        // Typo (near edit distance) — `nearest_keyword` catches `opsu → opus`.
        assert_eq!(suggest_model("opsu").as_deref(), Some("opus"));
        // Too far for the edit-distance bound, but a full ID *contains* the token —
        // the substring fallback catches `opus-4-8 → claude-opus-4-8`.
        assert_eq!(
            suggest_model("opus-4-8").as_deref(),
            Some("claude-opus-4-8")
        );
        // Neither matches ⇒ no guess.
        assert_eq!(suggest_model("gpt-5"), None);
    }
}
