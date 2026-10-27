//! The configuration error type. Each variant carries the structured data a fault is
//! about, and its `#[error]` is the one canonical line; presentation layers style it but
//! never re-phrase it. A language fault arrives as [`ConfigError::Lang`], already
//! rendered; the rest are the entry file's own faults and the ones the wiring layer and
//! the keymap raise. A carried `suggestion` becomes the "did you mean …?" fix.

use std::path::PathBuf;

use thiserror::Error;

/// A fault detected while loading or validating a configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// The main configuration file could not be read, most commonly because it is absent.
    #[error("could not read main configuration file: {path}")]
    ReadMainConfig {
        /// Path that could not be read.
        path: PathBuf,
    },

    /// The entry file's name does not end in `.afkd`, so it is refused by name before it is
    /// read.
    #[error("not a .afkd config file: {path}")]
    NotAfkdFile {
        /// The entry file that was refused.
        path: PathBuf,
    },

    /// An installed plugin's `afkd-plugin.toml` could not be read, parsed or believed. Raised
    /// by the wiring layer's discovery, located by path. A named fault rather than a skipped
    /// directory, so a config never quietly means something else because a manifest failed.
    #[error("plugin manifest: {path}: {problem}")]
    PluginManifest {
        /// The manifest file the fault is about.
        path: PathBuf,
        /// What is wrong with it, as one line.
        problem: String,
    },

    /// A `worker` or `trigger` selector named a kind no registered provider serves. Raised
    /// by the wiring layer's registry, since only it knows which kinds have a provider.
    #[error("unknown {role} kind: {kind} (line {line})")]
    UnknownKind {
        /// Which selector named the unknown kind (`worker` or `trigger`).
        role: String,
        /// The unrecognized kind token.
        kind: String,
        /// Line on which the selector appears.
        line: usize,
        /// The nearest registered kind for this `role`, when `kind` is a plausible typo.
        suggestion: Option<String>,
    },

    /// A vendor setting failed its provider's validation at wiring time, reported with a
    /// source line before any service runs.
    #[error("invalid {kind} setting `{key}`: {problem} (line {line})")]
    InvalidSetting {
        /// The provider kind whose setting is bad (the worker or trigger kind).
        kind: String,
        /// The offending setting key.
        key: String,
        /// Line of the offending setting, `0` when it is absent.
        line: usize,
        /// What is wrong, in plain language.
        problem: String,
    },

    /// A `keys { … }` block named a scope no keymap scope declares. Raised by
    /// [`crate::keymap`].
    #[error("unknown keys scope `{scope}` (line {line})")]
    KeyUnknownScope {
        /// The unrecognized scope block name.
        scope: String,
        /// Line of the scope block.
        line: usize,
    },

    /// A `keys` scope bound an action it does not define, such as
    /// `overview { service_strt s }`. Raised by [`crate::keymap`].
    #[error("unknown keys action `{action}` in scope `{scope}` (line {line})")]
    KeyUnknownAction {
        /// The scope the unknown action was written in.
        scope: String,
        /// The unrecognized action name.
        action: String,
        /// Line of the action binding.
        line: usize,
    },

    /// A `keys` binding value was not a key token: a named key, one printable char, or a
    /// `ctrl-<key>` chord. Raised by [`crate::keymap`].
    #[error("unknown key token `{token}` (line {line})")]
    KeyUnknownToken {
        /// The unrecognized key token, verbatim.
        token: String,
        /// Line of the binding the token appears on.
        line: usize,
    },

    /// A `keys` binding value was a sequence, a quoted atom with a space like `"g g"`, which
    /// is not supported. Raised by [`crate::keymap`].
    #[error("key sequences are not yet supported: `{atom}` (line {line})")]
    KeySequenceUnsupported {
        /// The space-containing atom that spelled a sequence.
        atom: String,
        /// Line of the binding the atom appears on.
        line: usize,
    },

    /// A `keys` binding spelled a `ctrl-` chord uppercase (`ctrl-U`). No terminal sends
    /// Ctrl+Shift+u apart from Ctrl+u, so no keystroke can match it; refused rather than
    /// normalized, since binding a different chord would hide the mistake. Raised by
    /// [`crate::keymap`].
    #[error("ctrl chord `{chord}` must spell its key lowercase (line {line})")]
    KeyCtrlUppercase {
        /// The offending atom, verbatim (`ctrl-U`).
        chord: String,
        /// Line of the binding the chord appears on.
        line: usize,
    },

    /// One key was bound to two actions in one `keys` block and scope: an author
    /// contradiction, unlike a cross-block steal, which only warns. Raised by
    /// [`crate::keymap`].
    #[error(
        "key `{key}` is bound to both `{first}` and `{second}` in scope `{scope}` (line {line})"
    )]
    KeyCollision {
        /// The key bound twice, as written (`ctrl-c`).
        key: String,
        /// The first action the key was bound to.
        first: String,
        /// The second (colliding) action.
        second: String,
        /// The scope the collision is in (`output.tree`).
        scope: String,
        /// Line of the second binding.
        line: usize,
    },

    /// A fault the language pipeline reports (lang-v2 §18), carried already rendered because
    /// the source text it renders against is gone once the load returns. `Display` is its
    /// §18.1 headline.
    #[error("{}", headline(rendered))]
    Lang {
        /// The line the diagnostic starts on.
        line: usize,
        /// The message alone, without location or severity.
        message: String,
        /// The §18.1 text form: headline, source line, carets, hints and notes.
        rendered: String,
        /// The §18.1 JSON form, one compact object.
        json: String,
    },
}

/// The `file:line:col: severity: message` headline of a rendered §18.1 diagnostic.
pub(crate) fn headline(rendered: &str) -> &str {
    rendered.lines().next().unwrap_or_default()
}

impl ConfigError {
    /// Whether this fault is fatal: the entry file is missing or not a `.afkd` file, so
    /// nothing was read. Every other variant lets the load keep collecting.
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            ConfigError::ReadMainConfig { .. } | ConfigError::NotAfkdFile { .. }
        )
    }

    /// The source line this fault carries, or `None` for the variants located by path.
    pub fn line(&self) -> Option<usize> {
        match self {
            ConfigError::ReadMainConfig { .. }
            | ConfigError::NotAfkdFile { .. }
            | ConfigError::PluginManifest { .. } => None,
            ConfigError::UnknownKind { line, .. }
            | ConfigError::InvalidSetting { line, .. }
            | ConfigError::KeyUnknownScope { line, .. }
            | ConfigError::KeyUnknownAction { line, .. }
            | ConfigError::KeyUnknownToken { line, .. }
            | ConfigError::KeySequenceUnsupported { line, .. }
            | ConfigError::KeyCtrlUppercase { line, .. }
            | ConfigError::KeyCollision { line, .. }
            | ConfigError::Lang { line, .. } => Some(*line),
        }
    }

    /// The location-free body for the findings card; the line lives in its own column.
    pub fn card_message(&self) -> String {
        match self {
            ConfigError::ReadMainConfig { path } => {
                format!("Main config not found: {}", path.display())
            }
            ConfigError::NotAfkdFile { path } => {
                format!("Not a .afkd config file: {}", path.display())
            }
            ConfigError::PluginManifest { path, problem } => {
                format!("Plugin manifest {}: {problem}", path.display())
            }
            ConfigError::UnknownKind { role, kind, .. } => {
                format!("Unknown {role} kind `{kind}`")
            }
            ConfigError::InvalidSetting {
                kind, key, problem, ..
            } => format!("Invalid {kind} setting `{key}`: {problem}"),
            ConfigError::KeyUnknownScope { scope, .. } => format!("Unknown keys scope `{scope}`"),
            ConfigError::KeyUnknownAction { scope, action, .. } => {
                format!("Unknown keys action `{action}` in `{scope}`")
            }
            ConfigError::KeyUnknownToken { token, .. } => format!("Unknown key token `{token}`"),
            ConfigError::KeySequenceUnsupported { atom, .. } => {
                format!("Key sequence `{atom}` is not yet supported")
            }
            ConfigError::KeyCtrlUppercase { chord, .. } => {
                format!("Ctrl chord `{chord}` must spell its key lowercase")
            }
            ConfigError::KeyCollision {
                key,
                first,
                second,
                scope,
                ..
            } => format!("Key `{key}` is bound to both `{first}` and `{second}` in `{scope}`"),
            ConfigError::Lang { message, .. } => message.clone(),
        }
    }

    /// The `→ fix` hint for the findings card; empty when a fault has no one-line fix.
    pub fn fix_note(&self) -> String {
        match self {
            ConfigError::ReadMainConfig { .. } => "Create it, or pass a path".to_string(),
            ConfigError::NotAfkdFile { .. } => {
                "Rewrite it as daemon.afkd; afkd no longer reads a v1 config".to_string()
            }
            ConfigError::PluginManifest { .. } => {
                "Fix the manifest, or remove the plugin directory".to_string()
            }
            // Empty when no candidate is close enough.
            ConfigError::UnknownKind { suggestion, .. } => suggestion
                .as_ref()
                .map(|s| format!("Did you mean `{s}`?"))
                .unwrap_or_default(),
            // The provider's own suggestion is already folded into `problem`.
            ConfigError::InvalidSetting { .. } => String::new(),
            ConfigError::KeyUnknownScope { .. } => {
                "Valid scopes: global, overview, output, info, confirm".to_string()
            }
            ConfigError::KeyUnknownAction { .. } => {
                "See examples/tour/top.afkd for the actions each scope binds".to_string()
            }
            ConfigError::KeyUnknownToken { .. } => {
                "Use a named key (up/enter/…), a printable char, or ctrl-<key>".to_string()
            }
            ConfigError::KeySequenceUnsupported { .. } => {
                "Bind a single key or one ctrl-<key> chord".to_string()
            }
            ConfigError::KeyCtrlUppercase { chord, .. } => format!(
                "Write `{}` — the terminal cannot distinguish Ctrl+Shift",
                chord.to_ascii_lowercase()
            ),
            ConfigError::KeyCollision { .. } => "Rebind one of the two actions".to_string(),
            // The hints ride inside the rendered block.
            ConfigError::Lang { .. } => String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    //! Covers the data-only behavior this module owns: the fatal and path-located
    //! splits, and the card wording of every variant.

    use super::*;

    /// The fatal set is **exactly** the two entry-file faults; every other variant is
    /// recoverable. Walked over every specimen so the split cannot silently drift.
    #[test]
    fn is_fatal_is_true_for_exactly_the_entry_file_faults() {
        for error in specimens() {
            let tag = tag(&error);
            assert_eq!(
                error.is_fatal(),
                matches!(tag, "ReadMainConfig" | "NotAfkdFile"),
                "{tag}: is_fatal disagrees with the entry-file set"
            );
        }
    }

    /// The refusal of an entry not named `.afkd` is pinned on every surface: the run
    /// path's `Display`, the card body naming the path and the fix pointing at v2.
    #[test]
    fn a_not_afkd_entry_is_pinned() {
        let error = ConfigError::NotAfkdFile {
            path: "/home/媒体 ops/.config/afkd/afkd.conf".into(),
        };
        assert_eq!(
            error.to_string(),
            "not a .afkd config file: /home/媒体 ops/.config/afkd/afkd.conf"
        );
        assert_eq!(
            error.card_message(),
            "Not a .afkd config file: /home/媒体 ops/.config/afkd/afkd.conf"
        );
        assert_eq!(
            error.fix_note(),
            "Rewrite it as daemon.afkd; afkd no longer reads a v1 config"
        );
        assert_eq!(error.line(), None);
        assert!(error.is_fatal());
    }

    /// The unpressable ctrl chord. All four surfaces are pinned because the fix note is
    /// the whole point of the fault: it has to hand the author the lowercase spelling,
    /// derived from the atom rather than restated.
    #[test]
    fn a_ctrl_uppercase_chord_is_pinned() {
        let ctrl_upper = ConfigError::KeyCtrlUppercase {
            chord: "ctrl-Q".into(),
            line: 12,
        };
        assert_eq!(
            ctrl_upper.to_string(),
            "ctrl chord `ctrl-Q` must spell its key lowercase (line 12)"
        );
        assert_eq!(
            ctrl_upper.card_message(),
            "Ctrl chord `ctrl-Q` must spell its key lowercase"
        );
        assert_eq!(
            ctrl_upper.fix_note(),
            "Write `ctrl-q` — the terminal cannot distinguish Ctrl+Shift"
        );
        assert_eq!(ctrl_upper.line(), Some(12));
    }

    // --- the whole catalogue, walked -------------------------------------------

    /// The variant name of a fault, as the specimen-coverage check's identity.
    ///
    /// The match is **exhaustive on purpose**: a new [`ConfigError`] variant fails to
    /// compile here, and its author then adds an arm **and** a specimen to
    /// [`specimens`] below (the count assert alone cannot catch a missing specimen,
    /// only a removed one).
    fn tag(error: &ConfigError) -> &'static str {
        match error {
            ConfigError::ReadMainConfig { .. } => "ReadMainConfig",
            ConfigError::NotAfkdFile { .. } => "NotAfkdFile",
            ConfigError::PluginManifest { .. } => "PluginManifest",
            ConfigError::UnknownKind { .. } => "UnknownKind",
            ConfigError::InvalidSetting { .. } => "InvalidSetting",
            ConfigError::KeyUnknownScope { .. } => "KeyUnknownScope",
            ConfigError::KeyUnknownAction { .. } => "KeyUnknownAction",
            ConfigError::KeyUnknownToken { .. } => "KeyUnknownToken",
            ConfigError::KeySequenceUnsupported { .. } => "KeySequenceUnsupported",
            ConfigError::KeyCtrlUppercase { .. } => "KeyCtrlUppercase",
            ConfigError::KeyCollision { .. } => "KeyCollision",
            ConfigError::Lang { .. } => "Lang",
        }
    }

    /// The number of [`ConfigError`] variants [`specimens`] must witness.
    const VARIANT_COUNT: usize = 12;

    /// The three **path-located** variants: [`ConfigError::line`] answers `None` and a
    /// [`Finding`](crate::Finding) renders their location as the bare path.
    const PATH_LOCATED: [&str; 3] = ["ReadMainConfig", "NotAfkdFile", "PluginManifest"];

    /// One specimen per [`ConfigError`] variant, plus a second wherever an arm
    /// **branches internally** and words each branch differently: every
    /// suggestion-carrying variant both with and without a candidate.
    ///
    /// The data is realistic rather than `foo`/`bar` — a non-ASCII name, values carrying spaces — so a wording that mangles its
    /// operand shows up in the assertions below.
    fn specimens() -> Vec<ConfigError> {
        vec![
            ConfigError::ReadMainConfig {
                path: "/home/ops/.config/afkd/daemon.afkd".into(),
            },
            // The v1 entry a config dir may still hold, under a non-ASCII home.
            ConfigError::NotAfkdFile {
                path: "/home/媒体 ops/.config/afkd/afkd.conf".into(),
            },
            ConfigError::PluginManifest {
                path: "/home/ops/.config/afkd/plugins/媒体-linear/afkd-plugin.toml".into(),
                problem: "declares plugin protocol 3; this afkd requires manifest v2 (proto = 2)".into(),
            },
            ConfigError::UnknownKind {
                role: "trigger".into(),
                kind: "intreval".into(),
                line: 12,
                suggestion: Some("interval".into()),
            },
            ConfigError::UnknownKind {
                role: "worker".into(),
                kind: "媒体".into(),
                line: 12,
                suggestion: None,
            },
            ConfigError::InvalidSetting {
                kind: "interval".into(),
                key: "every".into(),
                line: 27,
                problem: "`1 hour` is not a duration; did you mean `1h`?".into(),
            },
            ConfigError::KeyUnknownScope {
                scope: "overvew".into(),
                line: 59,
            },
            ConfigError::KeyUnknownAction {
                scope: "overview".into(),
                action: "service_frie".into(),
                line: 60,
            },
            ConfigError::KeyUnknownToken {
                token: "媒体".into(),
                line: 61,
            },
            ConfigError::KeySequenceUnsupported {
                atom: "g g".into(),
                line: 62,
            },
            ConfigError::KeyCtrlUppercase {
                chord: "ctrl-Q".into(),
                line: 63,
            },
            ConfigError::KeyCollision {
                key: "ctrl-r".into(),
                first: "reload".into(),
                second: "service_restart".into(),
                scope: "global".into(),
                line: 64,
            },
            ConfigError::Lang {
                line: 3,
                message: "unknown name \"sya\"".into(),
                rendered: "媒体/ingest.afkd:3:5: error: unknown name \"sya\"\n    sya(\"héllo 日本\")\n    ^^^\n  hint: did you mean \"say\"?\n".into(),
                json: "{}".into(),
            },
        ]
    }

    /// The catalogue-wide wording contract, walked over **every** variant rather than
    /// sampled: the pinned-by-example tests above each prove one of these invariants for
    /// one variant; this proves all of them for all of them.
    ///
    /// It deliberately does **not** assert that `fix_note` is non-empty:
    /// `InvalidSetting` (whose provider hint is already folded into `problem`) and `Lang`
    /// (whose hints ride inside the rendered block) return `String::new()` **by
    /// design**, and the renderer then omits the `→` column. The exact wording of each
    /// variant stays the sampled tests' job.
    #[test]
    fn every_error_variant_words_its_card_and_fix_to_the_catalogue_contract() {
        let mut seen = std::collections::BTreeSet::new();
        for error in specimens() {
            let tag = tag(&error);
            seen.insert(tag);

            // 1. The card body is one trimmed, non-empty line — it is a column in an
            //    aligned card, so a newline or an edge space breaks the layout.
            let card = error.card_message();
            assert!(!card.is_empty(), "{tag}: empty card message");
            assert_eq!(card.trim(), card, "{tag}: card message is not trimmed");
            assert!(
                !card.contains('\n'),
                "{tag}: multi-line card message: {card}"
            );

            // 2. The card body never carries the `(line N)` suffix `Display` owns —
            //    the line lives in the card's own `file:line` column.
            assert!(
                !card.contains("(line "),
                "{tag}: card message carries Display's line suffix: {card}"
            );

            // 3. Only the path-located variants locate without a line.
            assert_eq!(
                error.line().is_none(),
                PATH_LOCATED.contains(&tag),
                "{tag}: line() disagrees with the path-located set"
            );

            // 4. A carried suggestion always reaches the operator, whether the arm
            //    returns it bare or folds it into a longer note.
            if let ConfigError::UnknownKind {
                suggestion: Some(hint),
                ..
            } = &error
            {
                let fix = error.fix_note();
                assert!(
                    fix.contains(&format!("Did you mean `{hint}`?")),
                    "{tag}: fix note drops the suggestion `{hint}`: {fix}"
                );
            }

            // 5. A non-empty fix note is a single trimmed line, for the same reason
            //    as the card body. (Empty is legal — see the doc comment.)
            let fix = error.fix_note();
            if !fix.is_empty() {
                assert_eq!(fix.trim(), fix, "{tag}: fix note is not trimmed");
                assert!(!fix.contains('\n'), "{tag}: multi-line fix note: {fix}");
            }

            // 6. The `Display` one-liner — the run-path banner's text — is never empty.
            assert!(!error.to_string().is_empty(), "{tag}: empty Display");
        }

        assert_eq!(
            seen.len(),
            VARIANT_COUNT,
            "every ConfigError variant needs a specimen in `specimens()`; witnessed: {seen:?}"
        );
    }

    /// ADR-0074's prose convention, walked over **every** variant: each
    /// `card_message`/`fix_note` opens on a capital or on a literal the reader wrote (a
    /// backticked identifier, a path, an `@{…}` reference, a digit), ends without a
    /// period, and carries no contraction. Errors and warnings render in the *same*
    /// aligned card, so this is the error half of one convention — its warning twin is
    /// `warning::tests::every_warning_variant_words_its_card_to_the_prose_convention`,
    /// and both call the one predicate in [`crate::report`].
    ///
    /// A new variant with no wording cannot slip past: `card_message` and `fix_note` are
    /// exhaustive matches on `self`, so an unworded variant fails to **compile** long
    /// before it can fail this walk (the count assert in the catalogue test above only
    /// catches a *removed* specimen, never a missing one).
    ///
    /// A `Lang` fault is the one exemption: its message is v2's own §18.1 wording
    /// (lowercase, like a compiler's), and a card shows it as the rendered block, never
    /// in the aligned columns this convention governs.
    #[test]
    fn every_error_variant_words_its_card_to_the_prose_convention() {
        for error in specimens() {
            let tag = tag(&error);
            if tag == "Lang" {
                continue;
            }
            crate::report::assert_card_prose(tag, "card_message", &error.card_message());
            crate::report::assert_card_prose(tag, "fix_note", &error.fix_note());
        }
    }
}
