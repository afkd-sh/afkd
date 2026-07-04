//! The configuration **warning** type: a non-fatal note a config load may carry.
//!
//! Mirrors [`crate::error`], but for faults that do **not** stop a load. Loading
//! today reports the first *fault* and stops; a warning, by contrast, rides the
//! `Ok` path — the config still loads and validates. Each variant carries the
//! structured data a note is about, and the `Display` impl owns the **canonical
//! one-line message**, exactly as [`ConfigError`](crate::ConfigError) phrases a
//! fault once: presentation layers only print the `Display`, they never re-phrase
//! it. The only current warning is a deprecated `service` key still being used.

use std::path::PathBuf;

/// A non-fatal note surfaced by a successful configuration load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigWarning {
    /// A `service` block used a deprecated key spelling that still loads: `root`
    /// (preferred `work_dir`) or `on_trigger` (preferred `run`). One warning is
    /// recorded per deprecated key per service, the same per-occurrence
    /// granularity the config layer records faults with.
    DeprecatedServiceKey {
        /// The deprecated key as written (`root` or `on_trigger`).
        deprecated: &'static str,
        /// The preferred key to switch to (`work_dir` or `run`).
        preferred: &'static str,
        /// Name of the service the deprecated key appeared in.
        service: String,
        /// Line the deprecated key appears on.
        line: usize,
        /// The **actual source file** the deprecated key was written in, resolved
        /// through `include`s (stamped in [`crate::resolve`]). Per-file line numbers
        /// mean two occurrences can share a `line` while living in different files;
        /// this disambiguates them so a warning renders a usable `path:line`.
        file: PathBuf,
    },
}

impl ConfigWarning {
    /// The `<file>:<line>` locating this warning in its actual source file — pure
    /// data, the clickable location a rendering layer left-aligns into a column.
    pub fn location(&self) -> String {
        match self {
            ConfigWarning::DeprecatedServiceKey { file, line, .. } => {
                format!("{}:{line}", file.display())
            }
        }
    }

    /// The canonical worded body: ``deprecated key `<dep>` in `<svc>` ``. Phrased
    /// once, here, so a rendering layer can align columns without re-wording.
    pub fn deprecation_note(&self) -> String {
        match self {
            ConfigWarning::DeprecatedServiceKey {
                deprecated,
                service,
                ..
            } => format!("deprecated key `{deprecated}` in `{service}`"),
        }
    }

    /// The canonical worded fix: ``use `<preferred>` ``. The `→ <fix>` a rendering
    /// layer appends after the aligned body.
    pub fn fix_note(&self) -> String {
        match self {
            ConfigWarning::DeprecatedServiceKey { preferred, .. } => format!("use `{preferred}`"),
        }
    }

    /// The `<dep>→<preferred>` mapping this warning represents, for a summary
    /// caveat listing the distinct deprecations a run encountered.
    pub fn mapping(&self) -> String {
        match self {
            ConfigWarning::DeprecatedServiceKey {
                deprecated,
                preferred,
                ..
            } => format!("{deprecated}→{preferred}"),
        }
    }
}

impl std::fmt::Display for ConfigWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Composed from the same worded pieces a rendering layer aligns, so the
        // wording lives in exactly one place: `<file>:<line>  deprecated key `X` in
        // `svc`  → use `Y``. The `⚠` glyph and column alignment are the rendering
        // layer's to add — never re-worded, only decorated.
        write!(
            f,
            "{}  {}  → {}",
            self.location(),
            self.deprecation_note(),
            self.fix_note(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The canonical wording lives here once: `<path>:<line>` locates the key in its
    /// source file, the body names the deprecated key and its service, and the fix
    /// names the preferred spelling. No `⚠`/alignment (those are the rendering
    /// layer's), and the words no longer read "is deprecated".
    #[test]
    fn deprecated_service_key_renders_the_canonical_message() {
        let w = ConfigWarning::DeprecatedServiceKey {
            deprecated: "on_trigger",
            preferred: "run",
            service: "watcher".to_string(),
            line: 3,
            file: PathBuf::from("watcher.conf"),
        };
        assert_eq!(
            w.to_string(),
            "watcher.conf:3  deprecated key `on_trigger` in `watcher`  → use `run`",
        );
        // The accessors expose the same worded pieces the rendering layer aligns.
        assert_eq!(w.location(), "watcher.conf:3");
        assert_eq!(
            w.deprecation_note(),
            "deprecated key `on_trigger` in `watcher`"
        );
        assert_eq!(w.fix_note(), "use `run`");
        assert_eq!(w.mapping(), "on_trigger→run");
    }
}
