//! Validates an [`Agent`]'s generic settings into a typed Claude configuration, once per
//! agent at construction, so a bad vendor setting is a configuration error with a source
//! line before any run. `worker`, `timeout` and `skills` are core fields, never settings
//! here.

use afkd_lang::{Agent, SettingsError};

/// The effort levels the `claude` CLI accepts (`--effort`, verified v2.1.168).
pub(crate) const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The Claude models afkd recognizes: a living list, not a gate. An unknown model still
/// forwards to `--model` verbatim, so a brand-new one works before this list catches up;
/// it only earns `afkd lint`'s `unknown-model` finding. Checked against claude 2.1.312's
/// catalog, newest first within a family so the substring hint names the current
/// generation. Update it as models ship.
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
    "claude-sonnet-5-5",
    "claude-sonnet-5",
    "claude-sonnet-4-6",
    "claude-sonnet-4-5",
    "claude-haiku-5-5",
    "claude-haiku-4-5",
];

/// The permission modes the `claude` CLI accepts (`--permission-mode`, verified
/// 2.1.220). `default` is deliberate: 2.1.220 renamed it `manual` but still accepts it as
/// an undocumented alias for the same posture, so do not tidy it away.
pub(crate) const PERMISSION_MODES: [&str; 7] = [
    "acceptEdits",
    "auto",
    "bypassPermissions",
    "default",
    "dontAsk",
    "manual",
    "plan",
];

/// The settings keys the Claude worker recognizes; any other is rejected with a "did you
/// mean …?" hint. Only the tool-permission keys' names are validated: their rule values
/// are Claude's to judge.
const ALLOWED_KEYS: &[&str] = &[
    "model",
    "effort",
    "permission_mode",
    "allow",
    "deny",
    "session",
];

/// The keys a settings tree may hold more than once: the tool-permission lists, which
/// concatenate in source order.
const REPEATABLE_KEYS: &[&str] = &["allow", "deny"];

/// The keys this worker reads as a duration: none. Declared rather than omitted, since
/// the seam is declaration-driven.
pub const DURATION_KEYS: &[&str] = &[];

/// A validated per-agent Claude configuration, the plain values the launcher maps onto
/// flags; the default is no flags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeAgentConfig {
    /// Which model the agent uses.
    pub model: Option<String>,
    /// Effort level, one of `EFFORTS`.
    pub effort: Option<String>,
    /// Permission mode, one of `PERMISSION_MODES`.
    pub permission_mode: Option<String>,
    /// The tools the agent has, and what it may use, each a tool's name (`Edit`) or a rule on
    /// one (`Bash(make *)`), or `None` for every tool. Each built-in item's tool is loaded
    /// (`--tools`), so a built-in tool no item names is never seen. An MCP tool is named by
    /// its full name (`mcp__github__create_pull_request`) or a server's wildcard
    /// (`mcp__github__*`), and only the servers the items name are started
    /// (`--strict-mcp-config`), taken from the configurations claude would otherwise have
    /// read; the procs of `tools=` are never bounded. The item itself runs without asking
    /// (`--allowed-tools`): under `-p` nobody can answer a prompt, so a call no item allows is
    /// refused in every mode but `bypassPermissions`. Scoping, not confinement: Claude
    /// enforces it on itself, and the OS sandbox remains the security boundary.
    pub allow: Option<Vec<String>>,
    /// What the agent may never do, tool names and rules (`--disallowed-tools`), forwarded
    /// verbatim; it wins over `allow` in every mode, `bypassPermissions` included.
    pub deny: Vec<String>,
    /// The session key naming a resumable conversation, or `None` for a cold session per
    /// run. An `@{run:thread}` in it resolves per run against the claimed unit. The worker
    /// folds it into a deterministic id, so afkd keeps no key→id map.
    pub session: Option<String>,
}

/// Validates `agent`'s settings into a [`ClaudeAgentConfig`], or reports the first bad
/// setting. A `model` this worker does not know still validates, since it forwards to the
/// CLI as written; [`is_known_model`] is `afkd lint`'s to ask.
///
/// # Errors
///
/// Returns the [`SettingsError`] of the first bad setting.
pub fn validate(agent: &Agent) -> Result<ClaudeAgentConfig, SettingsError> {
    let s = &agent.settings;
    s.reject_unknown(ALLOWED_KEYS, REPEATABLE_KEYS)?;
    Ok(ClaudeAgentConfig {
        model: s.opt_scalar("model").map(str::to_owned),
        // A bad `effort` or `permission_mode` is a hard error, short-circuiting here.
        effort: s.opt_member("effort", &EFFORTS, "is not a recognized effort level")?,
        permission_mode: s.opt_member(
            "permission_mode",
            &PERMISSION_MODES,
            "is not a recognized permission mode",
        )?,
        // The rule grammar is Claude's to interpret, so the lists forward verbatim. An empty
        // `allow` is written, and gives no tools.
        allow: s.has("allow").then(|| s.list("allow")),
        deny: s.list("deny"),
        // Forwarded verbatim; its `@{run:thread}` resolves at run time.
        session: s.opt_scalar("session").map(str::to_owned),
    })
}

/// Whether `model` is one of the models afkd recognizes.
#[must_use]
pub fn is_known_model(model: &str) -> bool {
    KNOWN_MODELS.contains(&model)
}

/// The "did you mean …?" hint for an unrecognized model: a typo-distance match, else the
/// first known model containing the token (`opus-4-8 → claude-opus-4-8`), else none. Neither
/// names an older generation of the input's family, so `claude-sonnet-6` gets no hint where
/// the distance alone would offer `claude-sonnet-5`.
#[must_use]
pub fn suggest_model(unknown: &str) -> Option<&'static str> {
    let input = generation(unknown);
    let candidates: Vec<&'static str> = KNOWN_MODELS
        .iter()
        .copied()
        .filter(|model| match (&input, generation(model)) {
            (Some((family, version)), Some((other, other_version))) => {
                family != &other || other_version >= *version
            }
            _ => true,
        })
        .collect();
    afkd_lang::nearest_keyword(unknown, &candidates).or_else(|| {
        candidates
            .iter()
            .copied()
            .find(|model| model.contains(unknown))
    })
}

/// The family and numeric version of a model id shaped `[claude-]<family>-<n>[-<m>…]`
/// (`claude-sonnet-4-5` is `sonnet`, `[4, 5]`), or `None` for any other shape: an alias,
/// or an id with no version.
fn generation(model: &str) -> Option<(&str, Vec<u32>)> {
    let mut parts = model.strip_prefix("claude-").unwrap_or(model).split('-');
    let family = parts.next().filter(|family| !family.is_empty())?;
    let version = parts
        .map(|part| part.parse().ok())
        .collect::<Option<Vec<u32>>>()?;
    (!version.is_empty()).then_some((family, version))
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
            configuration: None,
            namespace: String::new(),
            line: 1,
            file: PathBuf::new(),
            worker_kind: super::super::WORKER_KIND.into(),
            timeout: Duration::from_secs(3600),
            // `skills` is a typed core field (ADR-0017 §3), not a vendor setting:
            // the provider never reads it, so it stays empty in these settings tests.
            skills: Vec::new(),
            settings: SettingsTree::from_entries(entries),
            plugin_settings: Vec::new(),
            reply: None,
            tools: Vec::new(),
            declared: None,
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
        let owned = |values: &[&str]| values.iter().map(ToString::to_string).collect::<Vec<_>>();
        // An unknown model is never an error: it forwards verbatim.
        let model = |model: &str| {
            (
                vec![scalar("model", model)],
                ClaudeAgentConfig {
                    model: Some(model.into()),
                    ..ClaudeAgentConfig::default()
                },
            )
        };
        let cases: Vec<(Vec<SettingsEntry>, ClaudeAgentConfig)> = vec![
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
            ),
            // The rule grammar (`Bash(git *)`) forwards unparsed (ADR-0013 §4), and a
            // list written on several lines folds into one permission set in source
            // order, silently — the shared accessor every generic list key reads.
            (
                vec![
                    list("allow", &["Bash(git *)", "Read"], 8),
                    scalar("model", "opus"),
                    list("allow", &["Edit(src/**)", "Bash(cargo test *)"], 10),
                    scalar("deny", "Bash(rm *)"),
                    list("deny", &["WebFetch", "WebSearch"], 12),
                ],
                ClaudeAgentConfig {
                    model: Some("opus".into()),
                    allow: Some(owned(&[
                        "Bash(git *)",
                        "Read",
                        "Edit(src/**)",
                        "Bash(cargo test *)",
                    ])),
                    deny: owned(&["Bash(rm *)", "WebFetch", "WebSearch"]),
                    ..ClaudeAgentConfig::default()
                },
            ),
            // An empty `allow` is written, and gives no tools; an unset one, every tool.
            (
                vec![list("allow", &[], 6), list("deny", &["Bash(rm *)"], 7)],
                ClaudeAgentConfig {
                    allow: Some(Vec::new()),
                    deny: owned(&["Bash(rm *)"]),
                    ..ClaudeAgentConfig::default()
                },
            ),
            (
                vec![list("deny", &["Bash(rm *)"], 7)],
                ClaudeAgentConfig {
                    deny: owned(&["Bash(rm *)"]),
                    ..ClaudeAgentConfig::default()
                },
            ),
            // Its `@{run:thread}`, if any, is the worker's to resolve.
            (
                vec![scalar("session", "digest")],
                ClaudeAgentConfig {
                    session: Some("digest".into()),
                    ..ClaudeAgentConfig::default()
                },
            ),
            (Vec::new(), ClaudeAgentConfig::default()),
            model("opus-4-8"),
            model("gpt-5"),
        ];
        for (entries, cfg) in cases {
            assert_eq!(validate(&agent_with(entries)), Ok(cfg));
        }
    }

    #[test]
    fn validate_rejects_with_key_and_line() {
        // `skills` and `timeout` are typed `Agent` fields (ADR-0017 §3 / ADR-0006 §3),
        // `worker` is the shell carrying the settings, and `max_turns` left the language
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
            unknown(list("tools", &["Read"], 8)),
            unknown(list("allowed_tools", &["Read"], 8)),
            unknown(list("disallowed_tools", &["Read"], 8)),
            // `model` is single-valued, so a second line is a load error naming the
            // line to delete — found by cardinality among tool lists that legally
            // repeat, rather than an agent silently running the first model.
            (
                vec![
                    list("allow", &["Bash(git *)", "Read"], 7),
                    at_line(scalar("model", "opus"), 8),
                    list("allow", &["Edit(src/**)"], 9),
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

    #[test]
    fn the_newest_models_are_known_before_their_family_elders() {
        let position = |model: &str| {
            KNOWN_MODELS
                .iter()
                .position(|known| *known == model)
                .unwrap_or_else(|| panic!("{model} is not in KNOWN_MODELS"))
        };
        for (newest, elders) in [
            (
                "claude-sonnet-5-5",
                &["claude-sonnet-5", "claude-sonnet-4-6", "claude-sonnet-4-5"][..],
            ),
            ("claude-haiku-5-5", &["claude-haiku-4-5"][..]),
        ] {
            assert!(is_known_model(newest), "{newest} is known");
            for elder in elders {
                assert!(
                    position(newest) < position(elder),
                    "{newest} before {elder}"
                );
            }
        }
        assert!(
            !is_known_model("claude-sonnet-6"),
            "claude-sonnet-6 is not known"
        );
    }

    #[test]
    fn suggest_model_never_looks_back_a_generation() {
        let cases = [
            // Every sonnet is older than 6, so there is nothing to offer.
            ("claude-sonnet-6", None),
            // A newer generation is still offered, an older one never.
            ("claude-haiku-5", Some("claude-haiku-5-5")),
            // A typo and a short token still find their model.
            ("claude-sonet-5-5", Some("claude-sonnet-5-5")),
            ("opus-4-8", Some("claude-opus-4-8")),
            ("opsu", Some("opus")),
            ("gpt-5", None),
        ];
        for (unknown, suggestion) in cases {
            assert_eq!(suggest_model(unknown), suggestion, "{unknown}");
        }
        let hint = suggest_model("claude-sonnet-4-7");
        assert!(
            !hint.is_some_and(|model| model.starts_with("claude-sonnet-4-")),
            "claude-sonnet-4-7 is offered {hint:?}"
        );
    }
}
