//! The canonical printer (lang-v2 §23 `afkd fmt`): a file that parses clean, back as the
//! one style afkd writes. [`fn@format`] settles the spellings the spec leaves to the
//! formatter (`canon`), prints the tree with its comments and blank lines (`print`, over
//! the document IR of `doc`), then checks the result: it must reparse to the same tree,
//! print to itself again and keep every comment, or it is [`FormatError::Unsound`] and
//! nothing is written.

use std::fmt;

use crate::agent::AgentDecl;
use crate::diag::{Diagnostic, Span};
use crate::lexer::lex;
use crate::parser::{parse, parse_settings};

mod canon;
mod doc;
mod print;
mod shape;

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
    canon::apply(&mut file);
    let out = print::file(&file, src);

    let reparsed = parse(&out, agents);
    if !reparsed.diagnostics.is_empty() {
        return Err(unsound("does not parse"));
    }
    if !shape::same(&file, &reparsed.file) {
        return Err(unsound("parses to a different tree"));
    }
    let mut again = reparsed.file;
    canon::apply(&mut again);
    if print::file(&again, &out) != out {
        return Err(unsound("prints differently a second time"));
    }
    same_comments(src, &out)?;
    Ok(out)
}

/// Where each `return` [`fn@format`] drops from package file `src` is written: one that
/// ends the body of a proc of one return type, whose value the body returns without it
/// (lang-v2 §7.6). A file that does not parse, which `format` refuses, is read off the
/// tree the parser recovers, so its procs are found all the same.
#[must_use]
pub fn droppable_returns(src: &str) -> Vec<Span> {
    // Only the tree is read, and the agent kinds feed only a syntax error's hint.
    let mut file = parse(src, &[]).file;
    canon::apply(&mut file)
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
    canon::apply_settings(&mut body);
    let out = print::settings(&body, src);

    let reparsed = parse_settings(&out, agents);
    if !reparsed.diagnostics.is_empty() {
        return Err(unsound("does not parse"));
    }
    if !shape::same_body(&body, &reparsed.body) {
        return Err(unsound("parses to different settings"));
    }
    let mut again = reparsed.body;
    canon::apply_settings(&mut again);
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
