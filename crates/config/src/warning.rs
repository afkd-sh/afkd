//! The configuration **warning** type: a non-fatal note a config load may carry.
//!
//! Mirrors [`crate::error`], but for faults that do **not** stop a load. Loading
//! today reports the first *fault* and stops; a warning, by contrast, rides the
//! `Ok` path — the config still loads and validates. Each variant carries the
//! structured data a note is about, and the `Display` impl owns the **canonical
//! one-line message**, exactly as [`ConfigError`](crate::ConfigError) phrases a
//! fault once: presentation layers only print the `Display`, they never re-phrase
//! it. The only current warning is a deprecated `service` key still being used.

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
    },
}

impl std::fmt::Display for ConfigWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigWarning::DeprecatedServiceKey {
                deprecated,
                preferred,
                service,
                line,
            } => write!(
                f,
                "service key `{deprecated}` is deprecated; use `{preferred}` \
                 (service `{service}`, line {line})",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The canonical wording lives here once: it names both keys, the service, and
    /// the line, and says "is deprecated".
    #[test]
    fn deprecated_service_key_renders_the_canonical_message() {
        let w = ConfigWarning::DeprecatedServiceKey {
            deprecated: "on_trigger",
            preferred: "run",
            service: "watcher".to_string(),
            line: 3,
        };
        assert_eq!(
            w.to_string(),
            "service key `on_trigger` is deprecated; use `run` (service `watcher`, line 3)",
        );
    }
}
