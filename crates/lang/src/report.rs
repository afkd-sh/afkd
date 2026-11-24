//! The collecting load's data model: a [`Finding`], an error located in its source file,
//! and the [`LoadOutcome`] a load that gathers every fault returns.

use std::path::PathBuf;

use crate::diag::{Lint, Span};
use crate::error::ConfigError;
use crate::model::Config;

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
    /// The `<file>:<line>` locating this finding; the bare path for a variant located by
    /// path, whose message already names it.
    #[must_use]
    pub fn location(&self) -> String {
        match self.error.line() {
            Some(line) => format!("{}:{line}", self.file.display()),
            None => self.file.display().to_string(),
        }
    }
}

/// One `afkd lint` rule broken in one file, rendered against that file's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintFinding {
    /// The rule it breaks.
    pub lint: Lint,
    /// The file it is in, as the load read it.
    pub file: PathBuf,
    /// The §18.1 text form, whose message leads with the rule's name, ending in a newline.
    pub rendered: String,
    /// The §18.1 JSON object, for `--log-format json`.
    pub json: String,
}

/// Asserts that one card cell obeys the `validate` prose convention (ADR-0074): sentence
/// case unless it opens on something the reader typed verbatim, no trailing period, no
/// contractions. An empty cell passes: an empty fix is legal.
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

/// The result of a collecting load: the config, present iff there were no errors, every
/// [`Finding`], the lint findings, and whether a fatal fault cut the load short.
#[derive(Debug, Default)]
pub struct LoadOutcome {
    /// The lowered config — `Some` **iff** `errors.is_empty()` (a clean lower).
    pub config: Option<Config>,
    /// Every accumulated fault, ordered by file and position.
    pub errors: Vec<Finding>,
    /// The checker's warnings, each a finding of the `afkd lint` rule it names, ordered by
    /// file and position. Only `afkd lint` prints them.
    pub lints: Vec<LintFinding>,
    /// Whether a fatal fault — a missing entry file, or one not named `.afk` — cut the
    /// load short before anything was read (the count is not exhaustive).
    pub stopped_early: bool,
    /// The config files the load read, the entry file first. Empty when `stopped_early`, so a
    /// presentation layer must not render it as full coverage.
    pub files: Vec<PathBuf>,
    /// Every `import "@scope/name"` of a plugin in every file the load read. Recorded even
    /// when the load has errors, since a file that imports a plugin still imports it.
    pub imports: Vec<ImportEdge>,
    /// The tests the load ran (§3.8), in load order. Empty unless the load ran them
    /// ([`Tests::Run`](crate::Tests::Run)) and found no error.
    pub tests: Vec<TestOutcome>,
    /// What each `inspect` of the tests a load updated
    /// ([`Tests::Update`](crate::Tests::Update)) wrote that its `want` does not say, in the
    /// order they ran (§3.8). Empty unless the load found no error.
    pub wants: Vec<WantEdit>,
}

/// One `want` that `afkd test --update` writes into a file (§3.8): an `inspect` whose `want` is
/// missing or differs from what it wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WantEdit {
    /// The file the call is written in, as the load's findings name it.
    pub file: PathBuf,
    /// The `inspect` call, as the span of its expression in `file`.
    pub call: Span,
    /// The value of its `want` argument, when the call writes one.
    pub want: Option<Span>,
    /// What the value is written as, on one line.
    pub text: String,
}

/// How one test a load ran ended (§3.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestOutcome {
    /// The package it is of, `main` for the entry file's.
    pub package: String,
    /// Its name.
    pub name: String,
    /// Why it failed and where; `None` when it passed.
    pub failure: Option<TestFailure>,
}

/// Where and why a test failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestFailure {
    /// The `fail(…)`'s reason, or the fault's, as the load's diagnostics word it.
    pub reason: String,
    /// The file of the statement that stopped it: relative to the test's package directory
    /// when it is in it, and otherwise as the load's findings print it.
    pub file: String,
    /// That statement's line.
    pub line: usize,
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

/// Covers the seam this module owns: how a [`Finding`] locates itself, and the
/// card-prose guard the error catalogue's prose walk calls.
#[cfg(test)]
mod tests {
    use super::*;

    /// A realistic package file path — nested, with a unicode segment and an
    /// extension — so a location that stringified the path wrong (or appended a
    /// separator) is visible, unlike a bare `foo.afk`.
    fn fixture_file() -> PathBuf {
        PathBuf::from("/home/ops/.config/afkd/services/媒体-ingest.afk")
    }

    /// The locating contract: a line-located fault renders `<file>:<line>`, while a
    /// **path-located** fault ([`ConfigError::line`] is `None`) renders the bare path, with
    /// no `:0` noise.
    #[test]
    fn location_renders_file_and_line_and_omits_the_line_for_path_located_faults() {
        let file = fixture_file();
        let line = 137;

        let finding = Finding {
            file: file.clone(),
            error: ConfigError::InvalidSetting {
                kind: "interval".into(),
                key: "every".into(),
                line,
                problem: "`1 hour` is not a duration".into(),
            },
        };
        assert_eq!(
            finding.location(),
            format!("{}:{line}", file.display()),
            "a line-located finding renders <file>:<line>"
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
}
