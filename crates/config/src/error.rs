//! The configuration error type.
//!
//! Each variant carries the structured data a fault is about — line numbers,
//! names, paths. The `thiserror` `#[error("…")]` attribute owns the **canonical
//! one-line message**; the CLI's presentation layer (`render`) adds banner
//! styling on top of that message rather than re-phrasing the fault. So the
//! facts of a fault are phrased here, once, and only the styling lives in the
//! front-end. A load ([`load_v2`](crate::load_v2)) accumulates a
//! [`Finding`](crate::Finding) per fault.
//!
//! A config language v2 fault arrives as [`ConfigError::Lang`], already rendered. The
//! other variants are the entry file's own faults and the ones the wiring layer and the
//! keymap raise over a lowered config. Some "unknown name" faults also carry a
//! **`suggestion`** — the nearest valid name for that context, when one is a plausible
//! typo — computed where those names are known and carried here as data;
//! [`ConfigError::suggestion`] exposes it so the renderer can format a "did you mean
//! …?" hint without re-deriving any name list.

use std::path::PathBuf;

use thiserror::Error;

/// A fault detected while loading or validating a configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// The main configuration file could not be read (most commonly absent).
    ///
    /// A missing main file surfaces here as a
    /// structured fault rather than through the generic error path.
    #[error("could not read main configuration file: {path}")]
    ReadMainConfig {
        /// Path that could not be read.
        path: PathBuf,
    },

    /// The entry file's name does not end in `.afkd` (lang-v2 §2.1). A config is
    /// written in config language v2 and its files end in `.afkd`, so an entry named
    /// anything else, a v1 `afkd.conf` among them, is refused by name before it is read:
    /// the load's one finding.
    #[error("not a .afkd config file: {path}")]
    NotAfkdFile {
        /// The entry file that was refused.
        path: PathBuf,
    },

    /// An installed plugin's `afkd-plugin.toml` could not be read, parsed, or believed
    /// (ADR-0082 §9). Raised by the wiring layer's discovery walk over
    /// `<config dir>/plugins`, **never** by the config language: the manifest is not
    /// afkd's own DSL, so it carries no line — like [`Self::ReadMainConfig`] it locates
    /// by path, and `problem` is the whole complaint (the parser's own, with
    /// its line/column, or afkd's own refusal).
    ///
    /// A broken manifest is a *named* fault rather than a skipped directory: a config
    /// whose meaning depends on what is installed must never quietly mean something
    /// else because a manifest failed to load.
    #[error("plugin manifest: {path}: {problem}")]
    PluginManifest {
        /// The manifest file the fault is about — the location a `Finding` renders.
        path: PathBuf,
        /// What is wrong with it, worded as one line by whoever refused it.
        problem: String,
    },

    /// A `worker` or `trigger` selector named a kind no registered provider
    /// serves.
    ///
    /// Raised by the wiring layer's provider registry (ADR-0006 §6), not the
    /// grammar: the core stores the kind as an opaque string and only the
    /// vendor-aware app knows which kinds have a provider. One variant serves
    /// both selectors — `role` (`worker` / `trigger`) distinguishes them.
    #[error("unknown {role} kind: {kind} (line {line})")]
    UnknownKind {
        /// Which selector named the unknown kind (`worker` or `trigger`).
        role: String,
        /// The unrecognized kind token.
        kind: String,
        /// Line on which the selector appears.
        line: usize,
        /// The nearest registered kind for this `role`, when `kind` is a
        /// plausible typo. Computed from the registry's registered kinds.
        suggestion: Option<String>,
    },

    /// A `plugin NAME { … }` block named a plugin that is not installed (ADR-0082 §1).
    ///
    /// Raised by the wiring layer, not the grammar, for exactly the reason
    /// [`Self::UnknownKind`] is: the core stores the block's name as an opaque string
    /// and only the vendor-aware app knows what is under the plugins root. The
    /// suggestion is drawn from the **installed** names alone — a companion is
    /// configured by what is on this host, so naming a compiled-in kind would be a
    /// worse hint than none.
    #[error("unknown plugin: {name} (line {line})")]
    UnknownPlugin {
        /// The plugin the block named, verbatim.
        name: String,
        /// Line the `plugin` keyword appears on.
        line: usize,
        /// The nearest **installed** plugin name, when `name` is a plausible typo.
        suggestion: Option<String>,
    },

    /// A `plugin NAME { … }` block named an installed plugin that is not a
    /// **companion** (ADR-0082 §1).
    ///
    /// A `plugin` block says "run this, with these settings", so it belongs to the one
    /// shape the daemon runs. A provider's settings are per *use* — two services may
    /// drive the same kind with different ones — and live in the `trigger`/`worker`
    /// block that names its kind; a conf pack's fragments are reached by an `include`.
    #[error("plugin {name} is a {shape}; only a companion takes a `plugin` block (line {line})")]
    PluginNotCompanion {
        /// The plugin the block named, verbatim.
        name: String,
        /// The shape it actually is (`provider` / `conf-pack`), as the manifest spells it.
        shape: String,
        /// Line the `plugin` keyword appears on.
        line: usize,
    },

    /// A `run_plugin NAME VERB` step named a verb the plugin's manifest does not
    /// declare (ADR-0082, amending §3).
    ///
    /// Raised by the wiring layer for the reason [`Self::UnknownPlugin`] is: the
    /// grammar keeps `run_plugin` closed and vendor-blind, so the *parse* is the same
    /// on every host and only the app, which reads the manifests, knows a plugin's
    /// declared vocabulary. The suggestion is drawn from that one plugin's declared
    /// verbs — no other plugin's verb would be a usable hint.
    #[error("unknown command `{verb}` on plugin {plugin} (line {line})")]
    UnknownPluginCommand {
        /// The plugin the step named, verbatim.
        plugin: String,
        /// The verb the step named, verbatim.
        verb: String,
        /// Line the `run_plugin` keyword appears on.
        line: usize,
        /// The nearest verb that plugin **declares**, when `verb` is a plausible typo.
        suggestion: Option<String>,
    },

    /// A `run_plugin NAME VERB` step named an installed plugin that is not a
    /// **provider** (ADR-0082, amending §3) — the mirror of [`Self::PluginNotCompanion`].
    ///
    /// Only a provider declares commands, so naming a companion or a conf pack here is
    /// a shape mistake, not a typo'd verb: reporting an unknown verb would send the
    /// operator hunting for a spelling that can never exist.
    #[error("plugin {name} is a {shape}; only a provider can supply a command (line {line})")]
    NotACommandProvider {
        /// The plugin the step named, verbatim.
        name: String,
        /// The shape it actually is (`companion` / `conf-pack`), as the manifest spells it.
        shape: String,
        /// Line the `run_plugin` keyword appears on.
        line: usize,
    },

    /// A vendor setting failed its provider's validation at wiring time.
    ///
    /// Vendor settings live in a generic settings tree the core never interprets
    /// (ADR-0006 §4/§6); each provider validates its own at construction and
    /// surfaces a bad one as this variant, so it gets the same structured banner
    /// — with a source line — as a syntax fault, before any service runs.
    #[error("invalid {kind} setting `{key}`: {problem} (line {line})")]
    InvalidSetting {
        /// The provider kind whose setting is bad (the worker or trigger kind).
        kind: String,
        /// The offending setting key.
        key: String,
        /// Line of the offending setting (`0` when the setting is absent).
        line: usize,
        /// Plain-language description of what is wrong (may include a hint).
        problem: String,
    },

    /// A `keys { … }` block named a scope that no keymap scope declares (keybindings
    /// slice 1): the top-level block names are `global`/`overview`/`output`/`info`/
    /// `confirm`. A hard error rather than a silent no-op, mirroring
    /// [`Self::KeyUnknownAction`]. Raised by [`crate::keymap`].
    #[error("unknown keys scope `{scope}` (line {line})")]
    KeyUnknownScope {
        /// The unrecognized scope block name.
        scope: String,
        /// Line of the scope block.
        line: usize,
    },

    /// A `keys` scope bound an action the scope does not define (keybindings slice 1):
    /// e.g. `overview { service_strt s }`. The legal action set is the stock-default
    /// table, so an unknown action is a hard error, never a silent no-op. Raised by
    /// [`crate::keymap`].
    #[error("unknown keys action `{action}` in scope `{scope}` (line {line})")]
    KeyUnknownAction {
        /// The scope the unknown action was written in.
        scope: String,
        /// The unrecognized action name.
        action: String,
        /// Line of the action binding.
        line: usize,
    },

    /// A `keys` binding value was not a recognized key token (keybindings slice 1):
    /// not a named key (`up`/`enter`/…), a single printable char, or a `ctrl-<key>`
    /// chord. A hard error. Raised by [`crate::keymap`].
    #[error("unknown key token `{token}` (line {line})")]
    KeyUnknownToken {
        /// The unrecognized key token, verbatim.
        token: String,
        /// Line of the binding the token appears on.
        line: usize,
    },

    /// A `keys` binding value was a **sequence** — a quoted atom containing a space,
    /// like `"g g"` (keybindings slice 1). Single-step bindings only this slice; a
    /// sequence is a hard error, the door left open for a later slice. Raised by
    /// [`crate::keymap`].
    #[error("key sequences are not yet supported: `{atom}` (line {line})")]
    KeySequenceUnsupported {
        /// The space-containing atom that spelled a sequence.
        atom: String,
        /// Line of the binding the atom appears on.
        line: usize,
    },

    /// A `keys` binding spelled a `ctrl-` chord with an uppercase letter (`ctrl-U`).
    /// It reads as Ctrl+Shift+u, which no terminal encodes distinctly — Ctrl+u and
    /// Ctrl+Shift+u go down the wire as the same single byte — so the chord is a value
    /// no keystroke can construct, yet it renders as the working `Ctrl+U` in the footer.
    /// A hard error rather than a silent normalization to `ctrl-u`: the author asked for
    /// something afkd cannot see, and binding a *different* chord would hide that.
    /// Raised by [`crate::keymap`].
    #[error("ctrl chord `{chord}` must spell its key lowercase (line {line})")]
    KeyCtrlUppercase {
        /// The offending atom, verbatim (`ctrl-U`).
        chord: String,
        /// Line of the binding the chord appears on.
        line: usize,
    },

    /// One physical key was bound to two different actions **in one `keys` block**,
    /// in one dispatch scope (keybindings slice 1) — an author contradiction in one
    /// place, so a hard error. A cross-*block* steal is a warning
    /// ([`crate::ConfigWarning::KeySteal`]), not this. Raised by [`crate::keymap`].
    #[error(
        "key `{key}` is bound to both `{first}` and `{second}` in scope `{scope}` (line {line})"
    )]
    KeyCollision {
        /// The key bound twice, in DSL spelling (`ctrl-c`, `enter`).
        key: String,
        /// The first action the key was bound to.
        first: String,
        /// The second (colliding) action.
        second: String,
        /// The scope the collision is in (`overview`, `output.tree`).
        scope: String,
        /// Line of the second binding.
        line: usize,
    },

    /// A fault the config language v2 pipeline (`afkd_lang`, ADR-0083) reports: a
    /// load, name, type or schema error, or a construct the runtime model cannot hold
    /// (lang-v2 §18). Carried **already rendered** — the §18.1 block and its JSON object —
    /// because the source text a v2 diagnostic is rendered against lives in the loaded
    /// program, which is gone once the load returns. `Display` is the §18.1 headline,
    /// `file:line:col: error: message`, the one line a run-path or reload narration has
    /// room for.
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

/// The first line of a rendered §18.1 diagnostic: its `file:line:col: severity: message`
/// headline.
pub(crate) fn headline(rendered: &str) -> &str {
    rendered.lines().next().unwrap_or_default()
}

impl ConfigError {
    /// The nearest valid name for a mistyped-name fault, when a plausible candidate
    /// exists — `None` for every other fault and when no candidate is close enough.
    ///
    /// Exposed as data so the presentation layer can format a "did you mean …?"
    /// hint without knowing any of the valid name sets (that knowledge stays in
    /// the layer that computed this value).
    pub fn suggestion(&self) -> Option<&str> {
        match self {
            ConfigError::UnknownKind { suggestion, .. }
            | ConfigError::UnknownPlugin { suggestion, .. }
            | ConfigError::UnknownPluginCommand { suggestion, .. } => suggestion.as_deref(),
            _ => None,
        }
    }

    /// Whether this fault is **fatal**: the entry file is missing or is not a `.afkd`
    /// file, so nothing was read and the load's one finding is this one, with the
    /// report flagged `stopped early`. Every other variant is **recoverable**: the
    /// load keeps collecting. This is the single source of truth for the
    /// fatal/recoverable split (the card's classification).
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            ConfigError::ReadMainConfig { .. } | ConfigError::NotAfkdFile { .. }
        )
    }

    /// The source line this fault carries, or `None` for the **path-located**
    /// variants (`ReadMainConfig`/`NotAfkdFile`/`PluginManifest`), which locate by path
    /// not line — a [`Finding`](crate::Finding) then renders their location as the bare
    /// path (their card message already carries it).
    pub fn line(&self) -> Option<usize> {
        match self {
            ConfigError::ReadMainConfig { .. }
            | ConfigError::NotAfkdFile { .. }
            | ConfigError::PluginManifest { .. } => None,
            ConfigError::UnknownKind { line, .. }
            | ConfigError::UnknownPlugin { line, .. }
            | ConfigError::PluginNotCompanion { line, .. }
            | ConfigError::UnknownPluginCommand { line, .. }
            | ConfigError::NotACommandProvider { line, .. }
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

    /// The **location-free** worded body for the aligned findings card, phrased
    /// once here (mirroring [`ConfigWarning::deprecation_note`](crate::ConfigWarning)).
    /// It drops the `(line N)` the [`Display`] one-liner carries — the line lives in
    /// the card's `file:line` column instead — and re-words per the card's error
    /// catalogue. [`Display`] itself is unchanged (the run-path banner keeps its
    /// current strings).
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
            ConfigError::UnknownPlugin { name, .. } => format!("Unknown plugin `{name}`"),
            ConfigError::PluginNotCompanion { name, shape, .. } => {
                format!("`{name}` is a {shape}; only a companion takes a `plugin` block")
            }
            ConfigError::UnknownPluginCommand { plugin, verb, .. } => {
                format!("Unknown command `{verb}` on plugin `{plugin}`")
            }
            ConfigError::NotACommandProvider { name, shape, .. } => {
                format!("`{name}` is a {shape}; only a provider can supply a command")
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
            // v2's own wording (§18.1), which a card shows as the rendered block.
            ConfigError::Lang { message, .. } => message.clone(),
        }
    }

    /// The `→ fix` hint for the aligned findings card, phrased once here (mirroring
    /// [`ConfigWarning::fix_note`](crate::ConfigWarning)). Empty when a fault has no
    /// actionable one-line fix (the renderer then omits the `→` column). For the
    /// suggestion-bearing variants it composes [`Self::suggestion`], so a
    /// "did you mean …?" flows into the fix column.
    pub fn fix_note(&self) -> String {
        // A "did you mean `X`?" hint, or empty when no candidate is close enough.
        let did_you_mean = || {
            self.suggestion()
                .map(|s| format!("Did you mean `{s}`?"))
                .unwrap_or_default()
        };
        match self {
            ConfigError::ReadMainConfig { .. } => "Create it, or pass a path".to_string(),
            ConfigError::NotAfkdFile { .. } => {
                "Rewrite it as daemon.afkd; afkd no longer reads a v1 config".to_string()
            }
            ConfigError::PluginManifest { .. } => {
                "Fix the manifest, or remove the plugin directory".to_string()
            }
            ConfigError::UnknownKind { .. } => did_you_mean(),
            // The provider's own suggestion is already folded into `problem`.
            ConfigError::InvalidSetting { .. } => String::new(),
            // Fold the nearest-installed hint with the
            // base note, which is the actionable half — the plugin has to be installed
            // before any block may configure it.
            ConfigError::UnknownPlugin { name, .. } => {
                let hint = did_you_mean();
                let base = format!("No plugin named `{name}` is installed");
                if hint.is_empty() {
                    base
                } else {
                    format!("{hint} ({base})")
                }
            }
            // The did-you-mean over the plugin's declared verbs is the whole note when
            // there is one; otherwise point at where the vocabulary is actually written,
            // which is the manifest and not afkd.
            ConfigError::UnknownPluginCommand { plugin, .. } => {
                let hint = did_you_mean();
                let base = format!("Plugin `{plugin}` declares no command by that name");
                if hint.is_empty() {
                    base
                } else {
                    format!("{hint} ({base})")
                }
            }
            // Shape-conditional, the mirror of `PluginNotCompanion` below: neither
            // non-provider shape has any command vocabulary at all, so each note says
            // what that shape *is* reached by instead.
            ConfigError::NotACommandProvider { shape, .. } => match shape.as_str() {
                "conf-pack" => "A conf pack's fragments are read by an `include` line".to_string(),
                _ => "A companion is run by a `plugin` block and speaks over the control \
                      socket"
                    .to_string(),
            },
            // Shape-conditional, because the two non-companion shapes are configured in
            // two different places and neither is a `plugin` block.
            ConfigError::PluginNotCompanion { shape, .. } => match shape.as_str() {
                "conf-pack" => "A conf pack's fragments are read by an `include` line".to_string(),
                _ => "A provider's settings go in the `trigger`/`worker` block that names \
                      its kind"
                    .to_string(),
            },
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

    use super::*;

    /// Every name-typo fault forwards its carried candidate through `suggestion`, and
    /// every other fault answers `None`.
    #[test]
    fn suggestion_is_exposed_only_by_name_typo_faults() {
        assert_eq!(
            ConfigError::UnknownKind {
                role: "trigger".into(),
                kind: "intreval".into(),
                line: 1,
                suggestion: Some("interval".into()),
            }
            .suggestion(),
            Some("interval"),
        );
        assert_eq!(
            ConfigError::UnknownPluginCommand {
                plugin: "@testplugs/linear".into(),
                verb: "commnt".into(),
                line: 1,
                suggestion: None,
            }
            .suggestion(),
            None,
        );
        // A fault that carries no suggestion field at all answers None.
        assert_eq!(
            ConfigError::KeyUnknownToken {
                token: "媒体".into(),
                line: 2,
            }
            .suggestion(),
            None
        );
    }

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
            ConfigError::UnknownPlugin { .. } => "UnknownPlugin",
            ConfigError::PluginNotCompanion { .. } => "PluginNotCompanion",
            ConfigError::UnknownPluginCommand { .. } => "UnknownPluginCommand",
            ConfigError::NotACommandProvider { .. } => "NotACommandProvider",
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
    const VARIANT_COUNT: usize = 16;

    /// The three **path-located** variants: [`ConfigError::line`] answers `None` and a
    /// [`Finding`](crate::Finding) renders their location as the bare path.
    const PATH_LOCATED: [&str; 3] = ["ReadMainConfig", "NotAfkdFile", "PluginManifest"];

    /// One specimen per [`ConfigError`] variant, plus a second wherever an arm
    /// **branches internally** and words each branch differently: each plugin shape,
    /// and every suggestion-carrying variant both with and without a candidate.
    ///
    /// The data is realistic rather than `foo`/`bar` — a scoped plugin name, a
    /// non-ASCII name, values carrying spaces — so a wording that mangles its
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
                problem: "declares plugin protocol 2; this afkd speaks 1".into(),
            },
            ConfigError::UnknownKind {
                role: "trigger".into(),
                kind: "intreval".into(),
                line: 12,
                suggestion: Some("interval".into()),
            },
            // Both suggestion branches of the plugin block's unknown-name fault, and a
            // scoped name — the shape a scoped name has — so a wording
            // that shears `@`/`/` off the operand shows up here.
            ConfigError::UnknownPlugin {
                name: "@testplugs/媒体-webui".into(),
                line: 21,
                suggestion: Some("@testplugs/媒体-webgui".into()),
            },
            ConfigError::UnknownPlugin {
                name: "媒体".into(),
                line: 21,
                suggestion: None,
            },
            // Both shapes a `plugin` block may not name, each worded to where its
            // settings actually go.
            ConfigError::PluginNotCompanion {
                name: "媒体-linear".into(),
                shape: "provider".into(),
                line: 21,
            },
            ConfigError::PluginNotCompanion {
                name: "媒体-house-style".into(),
                shape: "conf-pack".into(),
                line: 21,
            },
            // Both suggestion branches of the `run_plugin` unknown-verb fault, over a
            // scoped plugin name, so a wording that shears `@`/`/` off either operand
            // shows up here.
            ConfigError::UnknownPluginCommand {
                plugin: "@testplugs/媒体-linear".into(),
                verb: "commnt".into(),
                line: 21,
                suggestion: Some("comment".into()),
            },
            ConfigError::UnknownPluginCommand {
                plugin: "媒体-linear".into(),
                verb: "媒体".into(),
                line: 21,
                suggestion: None,
            },
            // Both shapes a `run_plugin` step may not name, each worded to what that
            // shape is reached by instead.
            ConfigError::NotACommandProvider {
                name: "媒体-webui".into(),
                shape: "companion".into(),
                line: 21,
            },
            ConfigError::NotACommandProvider {
                name: "媒体-house-style".into(),
                shape: "conf-pack".into(),
                line: 21,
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
            if let Some(hint) = error.suggestion() {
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
