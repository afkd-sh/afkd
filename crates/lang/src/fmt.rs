//! `afkd fmt`'s printer driver: a file's canonical text, and what happened to each file of a
//! run. The printer is chosen by path alone: a plugin's config file is a settings file,
//! everything else a package file. No fallback tries the other parser, since a package file
//! whose typo parses as settings would hide its error. [`format_tree`] formats a tree held in
//! memory; reading and writing the disk is the caller's.

use std::fmt;
use std::path::Path;

use crate::agent::AgentDecl;
use crate::diag::SourceFile;
use crate::fence::PLUGINS_DIR;
use crate::printer::{self, FormatError};

/// Why one file was not formatted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FmtFault {
    /// The file does not parse; each diagnostic already rendered.
    Syntax(Vec<String>),
    /// The file (or a directory on the way to it) could not be read or written.
    Io(String),
    /// The printed text failed the check named here, a printer bug, so nothing was written.
    Unsound(String),
}

impl fmt::Display for FmtFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(diagnostics) => {
                write!(f, "the file has {} syntax error(s)", diagnostics.len())
            }
            Self::Io(message) => f.write_str(message),
            Self::Unsound(check) => {
                write!(
                    f,
                    "the formatted text {check} (a printer bug); nothing written"
                )
            }
        }
    }
}

impl std::error::Error for FmtFault {}

/// What happened to one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FmtOutcome {
    /// It was already canonical; nothing was written.
    Unchanged,
    /// It was rewritten, or under `--check` would have been.
    Changed,
    /// It was left as it was, for this reason.
    Faulted(FmtFault),
}

/// One file `afkd fmt` visited, named as the operator will read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FmtFile {
    /// The path as printed, also every diagnostic's `file`.
    pub path: String,
    /// What happened to it.
    pub outcome: FmtOutcome,
}

/// Every file one `afkd fmt` visited, in the order it visited them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FmtReport {
    /// The files, arguments in order and each directory in walk order.
    pub files: Vec<FmtFile>,
}

impl FmtReport {
    /// Whether any file changed (or, under `--check`, would have).
    #[must_use]
    pub fn changed(&self) -> bool {
        self.files
            .iter()
            .any(|file| file.outcome == FmtOutcome::Changed)
    }

    /// Whether any file faulted.
    #[must_use]
    pub fn faulted(&self) -> bool {
        self.files
            .iter()
            .any(|file| matches!(file.outcome, FmtOutcome::Faulted(_)))
    }
}

/// A tree [`format_tree`] formatted: what happened to each file, and each file's text after.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FormattedTree {
    /// Each file, in the tree's order.
    pub report: FmtReport,
    /// Each file as `(path, text)`, in the tree's order: its canonical text, or its own text
    /// when it faulted.
    pub files: Vec<(String, String)>,
}

/// `src`'s canonical text through the settings or the package printer, with `agents` the agent
/// kinds the parser knows; a syntax error comes back rendered against `name`.
///
/// # Errors
///
/// Returns [`FmtFault::Syntax`] when `src` does not parse, and [`FmtFault::Unsound`] when the
/// printed text fails the check that guards the printer.
pub fn format_text(
    name: &str,
    settings: bool,
    src: &str,
    agents: &'static [AgentDecl],
) -> Result<String, FmtFault> {
    let printed = if settings {
        printer::format_settings(src, agents)
    } else {
        printer::format(src, agents)
    };
    printed.map_err(|err| match err {
        FormatError::Syntax(diagnostics) => {
            let file = SourceFile::new(name, src);
            FmtFault::Syntax(diagnostics.iter().map(|d| d.render(&file)).collect())
        }
        FormatError::Unsound(check) => FmtFault::Unsound(check),
    })
}

/// Whether `path` is a plugin's config file, which the settings printer formats: a file
/// directly in a `@scope` directory of a `plugins` directory. It is judged on `path` as given,
/// so a caller that holds a relative path makes it absolute first when it may name a file from
/// inside its scope directory.
#[must_use]
pub fn is_settings_path(path: &Path) -> bool {
    fn name(path: Option<&Path>) -> Option<&str> {
        path.and_then(Path::file_name)
            .and_then(|name| name.to_str())
    }
    let scope = path.parent();
    name(scope).is_some_and(|scope| scope.starts_with('@'))
        && name(scope.and_then(Path::parent)) == Some(PLUGINS_DIR)
}

/// Formats every file of the tree `files`, `(path, text)` with each path relative to the config
/// root, by its path's printer, with `agents` the agent kinds the parser knows. A file that
/// faults is left as it was, and the rest are formatted all the same.
#[must_use]
pub fn format_tree(files: &[(String, String)], agents: &'static [AgentDecl]) -> FormattedTree {
    let mut tree = FormattedTree::default();
    for (path, src) in files {
        let settings = is_settings_path(Path::new(path));
        let (outcome, text) = match format_text(path, settings, src, agents) {
            Ok(out) if out == *src => (FmtOutcome::Unchanged, out),
            Ok(out) => (FmtOutcome::Changed, out),
            Err(fault) => (FmtOutcome::Faulted(fault), src.clone()),
        };
        tree.report.files.push(FmtFile {
            path: path.clone(),
            outcome,
        });
        tree.files.push((path.clone(), text));
    }
    tree
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fmt_fault_is_an_error_that_reads_as_it_displays() {
        let fault = format_text("夜間.afk", false, "A :: (\n", &[]).expect_err("does not parse");
        assert!(matches!(fault, FmtFault::Syntax(_)), "{fault:?}");
        let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(fault.clone());
        assert_eq!(boxed.to_string(), fault.to_string());
        assert!(boxed.source().is_none());
    }
}
