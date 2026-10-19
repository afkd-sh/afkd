//! The accumulating-load data model: a [`Finding`] (an error located in a concrete
//! source file) and the [`LoadOutcome`] a collecting load returns.
//!
//! The load ([`crate::load_v2`]) gathers every fault rather than stopping at the first.
//! Those faults need a `file` to render a `file:line` column (warnings already carry
//! one); `Finding` is that seam — it pairs a `ConfigError` with the file it was found
//! in.

use std::path::PathBuf;

use crate::error::ConfigError;
use crate::model::Config;
use crate::warning::ConfigWarning;

/// A [`ConfigError`] located in a concrete source file. `file` is the file the fault
/// was found in: the file a diagnostic or a lowered construct is written in, else the
/// entry file.
#[derive(Debug)]
pub struct Finding {
    /// The source file the fault was found in.
    pub file: PathBuf,
    /// The fault itself.
    pub error: ConfigError,
}

impl Finding {
    /// The `<file>:<line>` locating this finding — the clickable location a rendering
    /// layer left-aligns into a column (mirroring
    /// [`ConfigWarning::location`](crate::ConfigWarning::location)). For the
    /// **path-located** variants ([`ConfigError::line`] is `None`) it renders the bare
    /// path — their card message already carries the path, so a `:0` would be noise.
    pub fn location(&self) -> String {
        match self.error.line() {
            Some(line) => format!("{}:{line}", self.file.display()),
            None => self.file.display().to_string(),
        }
    }

    /// Whether the underlying fault is fatal (see [`ConfigError::is_fatal`]).
    pub fn is_fatal(&self) -> bool {
        self.error.is_fatal()
    }

    /// The location-free card body (see [`ConfigError::card_message`]).
    pub fn card_message(&self) -> String {
        self.error.card_message()
    }

    /// The `→ fix` hint (see [`ConfigError::fix_note`]).
    pub fn fix_note(&self) -> String {
        self.error.fix_note()
    }

    /// The "did you mean …?" candidate, if any (see [`ConfigError::suggestion`]).
    pub fn suggestion(&self) -> Option<&str> {
        self.error.suggestion()
    }
}

/// Assert that one card cell obeys the `validate` prose convention (ADR-0074), naming
/// the offending variant `tag` and `field` when it does not. The one predicate both the
/// [`ConfigError`](crate::ConfigError) and [`ConfigWarning`] catalogue walks call, kept
/// beside the card's own data seam the way the TUI colocates
/// `legend::assert_title_case_labels` with the surface it guards.
///
/// The convention, in three rules:
///
/// - **Sentence case, with a literal exception.** The cell opens on a capital, unless
///   its first character is something the reader wrote or must type verbatim — a
///   backticked identifier, a `/`-rooted path, an `@{…}` reference, or a digit — which
///   stands exactly as written.
/// - **No trailing period.** These are card cells, not sentences.
/// - **No contractions.** `isn't`/`aren't`/`can't` read as chat, not as a diagnostic.
///
/// An **empty** cell passes: an empty fix is legal by design (the renderer then omits
/// the `→` column), and which variants rely on it is the catalogue tests' business.
#[cfg(test)]
pub(crate) fn assert_card_prose(tag: &str, field: &str, text: &str) {
    let Some(first) = text.chars().next() else {
        return;
    };
    assert!(
        first.is_uppercase() || matches!(first, '`' | '/' | '@') || first.is_ascii_digit(),
        "{tag}: {field} opens lowercase on a non-literal: {text}"
    );
    assert!(
        !text.ends_with('.'),
        "{tag}: {field} ends in a period: {text}"
    );
    assert!(
        !text.contains("n't"),
        "{tag}: {field} carries a contraction: {text}"
    );
}

/// The result of a **collecting** load: the config (present iff the load produced
/// zero errors and thus lowered cleanly), every accumulated [`Finding`], the non-fatal
/// [`ConfigWarning`]s the load raised, and whether a fatal fault cut the load short (so
/// the count is not exhaustive — the verdict flags `stopped early`).
#[derive(Debug, Default)]
pub struct LoadOutcome {
    /// The lowered config — `Some` **iff** `errors.is_empty()` (a clean lower).
    pub config: Option<Config>,
    /// Every accumulated fault, ordered by file and position.
    pub errors: Vec<Finding>,
    /// Non-fatal warnings the load raised, ordered by file and position.
    pub warnings: Vec<ConfigWarning>,
    /// Whether a fatal fault — a missing entry file, or one not named `.afkd` — cut the
    /// load short before anything was read (the count is not exhaustive).
    pub stopped_early: bool,
    /// The config files the load read — the entry file's package first, the entry file
    /// leading, then the imported packages'. A file that failed to read is never listed.
    ///
    /// **Empty when `stopped_early`**: nothing was read. A presentation layer must not
    /// render it as full coverage.
    pub files: Vec<PathBuf>,
    /// Every `import "@scope/name"` of a plugin in every file the load read. Recorded even
    /// when the load has errors, since a file that imports a plugin still imports it.
    pub imports: Vec<ImportEdge>,
}

/// One plugin `import` a v2 load read, located at the file it is **written in** — the seam
/// a caller asking "does any file of this config still import that plugin?" reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportEdge {
    /// The file the `import` is written in.
    pub file: PathBuf,
    /// The import's line in `file`.
    pub line: usize,
    /// The plugin's install name exactly as the import writes it, `@scope/name`.
    pub plugin: String,
}

#[cfg(test)]
mod tests {
    //! Cover the seam this module owns: how a [`Finding`] locates itself, and that
    //! it forwards the wording accessors to the [`ConfigError`] it wraps rather
    //! than re-phrasing anything.

    use super::*;

    /// A realistic package file path — nested, with a unicode segment and an
    /// extension — so a location that stringified the path wrong (or appended a
    /// separator) is visible, unlike a bare `foo.afkd`.
    fn fixture_file() -> PathBuf {
        PathBuf::from("/home/ops/.config/afkd/services/媒体-ingest.afkd")
    }

    /// The locating contract: a line-located fault renders `<file>:<line>` — the same
    /// string [`ConfigWarning::location`] renders for the same `(file, line)`, since
    /// both feed one column — while a **path-located** fault ([`ConfigError::line`] is
    /// `None`) renders the bare path, with no `:0` noise.
    ///
    /// The parity half is asserted only over the line-located case: `ConfigWarning`
    /// has no path-located variant (every warning carries a `line`), so the `None`
    /// arm is `Finding`'s alone.
    #[test]
    fn location_renders_file_and_line_and_omits_the_line_for_path_located_faults() {
        let file = fixture_file();
        let line = 137;

        // Parity: one `(file, line)` fixture, both surfaces, one expected string —
        // read from the warning surface rather than hand-written twice.
        let finding = Finding {
            file: file.clone(),
            error: ConfigError::InvalidSetting {
                kind: "interval".into(),
                key: "every".into(),
                line,
                problem: "`1 hour` is not a duration".into(),
            },
        };
        let warning = ConfigWarning::WeakWebhookId {
            service: "媒体-ingest".into(),
            id_len: 10,
            line,
            file: file.clone(),
        };
        assert_eq!(
            finding.location(),
            warning.location(),
            "a finding and a warning must locate the same (file, line) identically"
        );
        assert!(
            finding.location().ends_with(":137"),
            "{}",
            finding.location()
        );

        // Path-located: the fault's own message carries the path, so the location is
        // the bare file — not a `:0` placeholder.
        let finding = Finding {
            file: file.clone(),
            error: ConfigError::PluginManifest {
                path: "/home/ops/.config/afkd/plugins/媒体-linear/afkd-plugin.toml".into(),
                problem: "missing field `exec`".into(),
            },
        };
        assert_eq!(finding.location(), file.display().to_string());
    }

    /// The prose guard **bites**: each of the three rules it enforces is driven over a
    /// cell that breaks it and one that keeps it, so a guard that silently accepted
    /// everything (the failure mode a walk of already-correct wording cannot see) is
    /// red here. The accepted set is the literal exception in full — backtick, path,
    /// `@{…}` reference, digit — plus the empty cell an omitted `→` column relies on.
    #[test]
    fn assert_card_prose_accepts_the_convention_and_rejects_each_break() {
        for good in [
            "",
            "Unknown step `frobnicate` in workflow `w`",
            "`sparkline_style` was removed — delete this line",
            "/home/ops/.config/afkd/afkd.conf is not readable",
            "@{run:scratch_dir} is not bound here",
            "31 is not a day every month has",
        ] {
            assert_card_prose("Good", "card_message", good);
        }
        for (bad, why) in [
            ("unknown step `frobnicate`", "lowercase lead"),
            ("Unknown step `frobnicate`.", "trailing period"),
            ("Commas aren't used here", "contraction"),
        ] {
            let caught = std::panic::catch_unwind(|| {
                assert_card_prose("Bad", "card_message", bad);
            });
            assert!(caught.is_err(), "the guard slept through a {why}: {bad}");
        }
    }

    /// A `Finding` is a locating wrapper, not a re-phrasing one: every accessor
    /// answers exactly what the wrapped [`ConfigError`] answers. Asserted against the
    /// error's own answers over a fatal fault, a recoverable one, and a
    /// suggestion-carrying one, so it cannot pass by restating a literal.
    #[test]
    fn a_finding_forwards_every_accessor_to_its_error() {
        let errors = [
            // Fatal, path-located, and its fix note is non-empty.
            ConfigError::ReadMainConfig {
                path: "/home/ops/.config/afkd/daemon.afkd".into(),
            },
            // Recoverable, no suggestion, and a deliberately **empty** fix note —
            // forwarding must not substitute anything for it.
            ConfigError::InvalidSetting {
                kind: "interval".into(),
                key: "every".into(),
                line: 42,
                problem: "`1 hour` is not a duration; did you mean `1h`?".into(),
            },
            // Recoverable, carries a suggestion that its fix note folds in.
            ConfigError::UnknownKind {
                role: "trigger".into(),
                kind: "intreval".into(),
                line: 42,
                suggestion: Some("interval".into()),
            },
        ];
        for error in errors {
            let expected = (
                error.is_fatal(),
                error.card_message(),
                error.fix_note(),
                error.suggestion().map(str::to_string),
            );
            let finding = Finding {
                file: fixture_file(),
                error,
            };
            assert_eq!(
                (
                    finding.is_fatal(),
                    finding.card_message(),
                    finding.fix_note(),
                    finding.suggestion().map(str::to_string),
                ),
                expected,
                "finding must forward every accessor unchanged"
            );
        }
    }
}
