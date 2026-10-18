//! The accumulating-load data model: a [`Finding`] (an error located in a concrete
//! source file) and the [`LoadOutcome`] a collecting load returns.
//!
//! The ordinary load pipeline ([`crate::resolve::ConfigLoaderBuilder::load`]) reports
//! the **first** [`ConfigError`] and stops. The `validate` surface instead drives a
//! *collecting* variant that keeps walking, gathering every trustworthy fault. Those
//! faults need a `file` to render a `file:line` column (warnings already carry one via
//! [`crate::resolve`]); `Finding` is that seam — it pairs a `ConfigError` with the
//! file it was found in, threaded at the collection boundary.

use std::path::PathBuf;

use crate::error::ConfigError;
use crate::model::Config;
use crate::warning::ConfigWarning;

/// A [`ConfigError`] located in a concrete source file. `file` is the file the fault
/// was found in — for a parse-phase fault, the file being parsed (correct across
/// `include`s); for a semantic-phase fault, the construct's own file when it carries
/// one, else the root config path.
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
/// [`ConfigWarning`]s the load raised, and whether a fatal bail cut the scan short (so
/// the count is not exhaustive — the verdict flags `stopped early`).
#[derive(Debug, Default)]
pub struct LoadOutcome {
    /// The lowered config — `Some` **iff** `errors.is_empty()` (a clean lower).
    pub config: Option<Config>,
    /// Every accumulated fault, in discovery order (parse-phase then semantic-phase).
    pub errors: Vec<Finding>,
    /// Non-fatal warnings the load raised (sandbox widening, empty workflows), in
    /// discovery order.
    pub warnings: Vec<ConfigWarning>,
    /// Whether a fatal fault cut the scan short before EOF (the count is not
    /// exhaustive).
    pub stopped_early: bool,
    /// The config files the walk read — the root followed by its `include` closure, in
    /// discovery order, deduplicated. A file that failed to read is never listed.
    ///
    /// **Not exhaustive when `stopped_early`**: the walk never reached EOF and stops
    /// following includes at the bail, so files beyond it were never read. A presentation
    /// layer must not render a partial list as full coverage.
    pub files: Vec<PathBuf>,
    /// Every `include` directive the walk followed, in discovery order — the *directive*
    /// closure to `files`'s *read* one. A directive whose target could not be read still
    /// appears (a config that names a file still names it), and a file reached twice
    /// appears twice even though it is spliced once.
    ///
    /// **Not exhaustive when `stopped_early`**, for the same reason `files` is not: the
    /// walk stops following includes at a fatal bail.
    ///
    /// The **collecting** walk's only. The first-`Err`
    /// [`load`](crate::ConfigLoaderBuilder::load) records no edges: it stops at the first
    /// fault, and no caller of it wants the list.
    pub includes: Vec<IncludeEdge>,
    /// Every `import "@scope/name"` of a plugin in every file a v2 load read — `includes`'
    /// twin for a language whose files import rather than include. Recorded even when the
    /// load has errors, since a file that imports a plugin still imports it. Empty for v1.
    pub imports: Vec<ImportEdge>,
}

/// One `include` directive the collecting walk followed, located at the file it is
/// **written in** — the seam a caller asking "does this config reach into that tree?"
/// reads, since a read fault is stamped with its *target* and so cannot answer it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncludeEdge {
    /// The file the `include` directive is written in.
    pub file: PathBuf,
    /// The directive's line in `file`.
    pub line: usize,
    /// The target exactly as the directive writes it, quotes stripped — the string an
    /// operator has to go and find, which a resolved path is not.
    pub target: String,
    /// What the target resolved to, lexically normalised: the file itself for a literal
    /// target, the **directory** that is scanned for a patterned one.
    ///
    /// A glob's members are deliberately not expanded here. They depend on what is on
    /// disk at load time, while the question "does this directive reach into that tree"
    /// does not — and a glob whose directory cannot even be listed still has to answer it.
    pub resolved: PathBuf,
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

    /// A realistic include path — nested under a conf.d, with a unicode segment and
    /// an extension — so a location that stringified the path wrong (or appended a
    /// separator) is visible, unlike a bare `foo.conf`.
    fn fixture_file() -> PathBuf {
        PathBuf::from("/home/ops/.config/afkd/services/媒体-ingest.conf")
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
            error: ConfigError::ServiceWithoutTrigger {
                name: "媒体-ingest".into(),
                line,
            },
        };
        let warning = ConfigWarning::EmptyWorkflow {
            name: "媒体-ingest".into(),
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
        // the bare file — notably *not* the `:5` the variant happens to carry, and
        // not a `:0` placeholder.
        let finding = Finding {
            file: file.clone(),
            error: ConfigError::ReadInclude {
                path: "conf.d/services/媒体-ingest.conf".into(),
                line: 5,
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
                path: "/home/ops/.config/afkd/afkd.conf".into(),
            },
            // Recoverable, no suggestion, and a deliberately **empty** fix note —
            // forwarding must not substitute anything for it.
            ConfigError::IncludeTooDeep {
                path: "conf.d/services/媒体-ingest.conf".into(),
                limit: 8,
            },
            // Recoverable, carries a suggestion that its fix note folds in.
            ConfigError::UnknownStep {
                word: "run_agnet".into(),
                line: 42,
                owner: "service `媒体-ingest`".into(),
                suggestion: Some("run_agent".into()),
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
