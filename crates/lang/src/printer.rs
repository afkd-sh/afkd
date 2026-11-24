//! The canonical printer (`afkd fmt`): a file that parses clean, back as the
//! one style afkd writes, but for the lines between a `// fmt: off` and a `// fmt: on`
//! (`verbatim`), which it keeps as written. [`fn@format`] settles the spellings the spec
//! leaves to the formatter (`canon`), prints the tree with its comments and blank lines
//! (`print`, over the document IR of `doc`), then checks the result: it must reparse to the
//! same tree, print to itself again and keep every comment, or it is
//! [`FormatError::Unsound`] and nothing is written.

use std::fmt;

use crate::agent::AgentDecl;
use crate::ast::{Item, StmtKind};
use crate::diag::{Diagnostic, Lint, Span};
use crate::lexer::lex;
use crate::parser::{parse, parse_settings};
use verbatim::{Marker, Markers};

mod canon;
mod doc;
mod print;
mod shape;
mod verbatim;

/// Why a file was not formatted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatError {
    /// The file does not parse clean; these are its errors.
    Syntax(Vec<Diagnostic>),
    /// The printed text failed the check named here: a printer bug.
    Unsound(String),
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(diagnostics) => {
                write!(f, "the file has {} syntax error(s)", diagnostics.len())
            }
            Self::Unsound(check) => write!(f, "the formatted text {check}"),
        }
    }
}

impl std::error::Error for FormatError {}

/// A package file's canonical text, in a load that knows the agent kinds `agents`.
///
/// # Errors
///
/// Returns [`FormatError::Syntax`] when `src` does not parse, and [`FormatError::Unsound`] when the
/// printed text fails the check that guards the printer.
pub fn format(src: &str, agents: &'static [AgentDecl]) -> Result<String, FormatError> {
    let parsed = parse(src, agents);
    if !parsed.diagnostics.is_empty() {
        return Err(FormatError::Syntax(parsed.diagnostics));
    }
    let mut file = parsed.file;
    canon::apply(&mut file, &Markers::new(src));
    let out = print::file(&file, src);

    let reparsed = parse(&out, agents);
    if !reparsed.diagnostics.is_empty() {
        return Err(unsound("does not parse"));
    }
    if !shape::same(&file, &reparsed.file) {
        return Err(unsound("parses to a different tree"));
    }
    let mut again = reparsed.file;
    canon::apply(&mut again, &Markers::new(&out));
    if print::file(&again, &out) != out {
        return Err(unsound("prints differently a second time"));
    }
    same_comments(src, &out)?;
    Ok(out)
}

/// The lines of the expression statement of a test block in package file `src` that starts at
/// `at.start`, as [`fn@format`] prints them: the first line indented as the statement is, and
/// no line break after the last. `None` when `src` does not parse, when no such statement is
/// in a test, and when it is between a `// fmt: off` and its `// fmt: on`, whose lines `format`
/// keeps as written.
#[must_use]
pub(crate) fn format_stmt(src: &str, at: Span, agents: &'static [AgentDecl]) -> Option<String> {
    let parsed = parse(src, agents);
    if !parsed.diagnostics.is_empty() {
        return None;
    }
    let mut file = parsed.file;
    canon::apply(&mut file, &Markers::new(src));
    let mut found = None;
    for item in &file.items {
        if let Item::Test(test) = item {
            test.body.each(&mut |stmt| {
                let is_it = stmt.span.start == at.start && matches!(stmt.kind, StmtKind::Expr(_));
                if is_it && found.is_none() {
                    found = Some(stmt);
                }
            });
        }
    }
    let stmt = found?;
    if print::reading(&file, src)
        .kept
        .iter()
        .any(|kept| kept.contains(&at.start))
    {
        return None;
    }
    let line = src[..at.start].rfind('\n').map_or(0, |at| at + 1);
    Some(print::statement(stmt, src, at.start - line))
}

/// Where each `return` [`fn@format`] drops from package file `src` is written: one that
/// ends the body of a proc of one return type, whose value the body returns without it
/// (reference §4.8). A file that does not parse, which `format` refuses, is read off the
/// tree the parser recovers, so its procs are found all the same.
#[must_use]
pub fn droppable_returns(src: &str) -> Vec<Span> {
    // Only the tree is read, and the agent kinds feed only a syntax error's hint.
    let mut file = parse(src, &[]).file;
    canon::apply(&mut file, &Markers::new(src))
}

/// `afkd lint`'s `fmt-marker` findings in package file `src`: each `// fmt: off` and
/// `// fmt: on` [`fn@format`] reads as a plain comment, in source order. That is a
/// `// fmt: on` with no stretch open in its container, a marker among the imports, which
/// `format` sorts, and one inside an expression. A marker between a `// fmt: off` and its
/// `// fmt: on` is kept text, which `format` does not read, and a file that does not parse,
/// which `format` refuses, has no finding.
#[must_use]
pub fn fmt_markers(src: &str) -> Vec<Diagnostic> {
    // The agent kinds feed only a syntax error's hint.
    let parsed = parse(src, &[]);
    if !parsed.diagnostics.is_empty() {
        return Vec::new();
    }
    let mut file = parsed.file;
    let markers = Markers::new(src);
    canon::apply(&mut file, &markers);
    let reading = print::reading(&file, src);
    let imports: Vec<usize> = file
        .imports
        .iter()
        .flat_map(|import| {
            import
                .trivia
                .leading()
                .iter()
                .chain(import.trivia.trailing())
        })
        .map(|comment| comment.span.start)
        .collect();
    markers
        .iter()
        .filter(|(at, _)| !reading.kept.iter().any(|kept| kept.contains(at)))
        .filter(|(at, _)| !reading.read.contains(at))
        .map(|(at, marker)| {
            let text = match marker {
                Marker::Off => verbatim::OFF,
                Marker::On => verbatim::ON,
            };
            let span = Span::new(at, at + text.len());
            if reading.stray.contains(&at) {
                Diagnostic::warning(
                    Lint::FmtMarker,
                    span,
                    format!(
                        "`{text}` has no `{}` before it in its block, so it turns nothing \
                         back on",
                        verbatim::OFF
                    ),
                )
                .hint(format!(
                    "put `{}` on a line of its own before the lines to keep, in the same \
                     block, or delete this line",
                    verbatim::OFF
                ))
            } else if imports.contains(&at) {
                Diagnostic::warning(
                    Lint::FmtMarker,
                    span,
                    format!("`{text}` is among the imports, which afkd fmt always sorts"),
                )
                .hint("put it after the last import")
            } else {
                Diagnostic::warning(
                    Lint::FmtMarker,
                    span,
                    format!("`{text}` is inside an expression, where afkd fmt does not read it"),
                )
                .hint(
                    "put it on a line of its own between two statements, settings, \
                     declarations, list items or map entries",
                )
            }
        })
        .collect()
}

/// A settings file's canonical text, a plugin config file, in a load that knows the agent
/// kinds `agents`.
///
/// # Errors
///
/// Returns [`FormatError::Syntax`] when `src` does not parse, and [`FormatError::Unsound`] when the
/// printed text fails the check that guards the printer.
pub fn format_settings(src: &str, agents: &'static [AgentDecl]) -> Result<String, FormatError> {
    let parsed = parse_settings(src, agents);
    if !parsed.diagnostics.is_empty() {
        return Err(FormatError::Syntax(parsed.diagnostics));
    }
    let mut body = parsed.body;
    canon::apply_settings(&mut body, &Markers::new(src));
    let out = print::settings(&body, src);

    let reparsed = parse_settings(&out, agents);
    if !reparsed.diagnostics.is_empty() {
        return Err(unsound("does not parse"));
    }
    if !shape::same_body(&body, &reparsed.body) {
        return Err(unsound("parses to different settings"));
    }
    let mut again = reparsed.body;
    canon::apply_settings(&mut again, &Markers::new(&out));
    if print::settings(&again, &out) != out {
        return Err(unsound("prints differently a second time"));
    }
    same_comments(src, &out)?;
    Ok(out)
}

fn unsound(check: &str) -> FormatError {
    FormatError::Unsound(check.to_owned())
}

/// Checks `out` holds the comments of `src`, each as often, line ends aside.
fn same_comments(src: &str, out: &str) -> Result<(), FormatError> {
    let comments = |text: &str| {
        let mut all: Vec<String> = lex(text)
            .comments
            .iter()
            .map(|span| text[span.start..span.end].replace('\r', ""))
            .collect();
        all.sort();
        all
    };
    if comments(src) == comments(out) {
        Ok(())
    } else {
        Err(unsound("loses or repeats a comment"))
    }
}
