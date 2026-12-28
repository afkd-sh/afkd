//! The canonical printer (`afk fmt`): a file that parses clean, back as the
//! one style afkd writes, but for the lines between a `// fmt: off` and a `// fmt: on`
//! (`verbatim`), which it keeps as written. The printer settles the spellings the spec
//! leaves to the formatter (`canon`), prints the tree with its comments and blank lines
//! (`print`, over the document IR of `doc`), then checks the result: it must reparse to the
//! same tree, print to itself again and keep every comment, or it is
//! [`FormatError::Unsound`] and nothing is written.
//!
//! A call on its own type's value is written as a `|>` step (§3.8), `str.trim(s)` as
//! `s |> str.trim`, `ok(r)` as `r |> ok`: a call into a std package named after a type, `str`,
//! `int`, `float`, `bool`, `duration`, `list`, `map`, `result` or `time`, whose declared first
//! parameter is the package's type, or a `str` when it returns the package's type, a `result`
//! of it or an optional of it, as the parsers `int.from_str`, `float.from_str`,
//! `bool.from_str`, `bool.parse_str` and `time.parse` do. The tree keeps its meaning, since
//! `x |> f(a)` is the call `f(x, a)`, and the printer lays the chain out and breaks a long one
//! before each `|>`. A call with a `mut` or named first argument, one under `ask`, and any
//! call of another package, stays as written.
//!
//! A top-level constant whose whole value is a struct literal, `NAME :: Team{ … }`, is
//! written as a settings body, `NAME :: Team { … }`, laid out as a service's settings are
//! (§5.3), where the declarations `afk fmt` can see say a body may name the struct: a
//! [`TreeDecls`] of the tree it formats, whose index the resolver's own reading of a header
//! answers from, as the load would. A name the index cannot place, a literal with types in
//! brackets, of a generic struct or an alias that takes type parameters, of a plugin's, std
//! or conf pack's type, in code or inside an expression, or holding a `// fmt: off` or
//! `// fmt: on`, an `if`, `match`, `with`, `jailed`, `parallel`, inline proc or `$` field
//! value, is left as written, and so is every constant of a test file (`_test.afk`), which
//! may hold no settings body. [`BodyRewrites`] tells `afk lint` the same constants.
//!
//! A `return` that ends a proc's body, or a block, `match` arm or branch that ends it, is
//! written as the value alone in a proc that writes its one `-> T`, and taken out in a
//! declared proc that returns nothing (§4.8). `needless_returns` tells where, which is what
//! `afk lint`'s `needless-return` reports.

use std::fmt;

use crate::agent::AgentDecl;
use crate::ast::{self, Item, QName, StmtKind};
use crate::diag::{Diagnostic, Lint, Span};
use crate::lexer::lex;
use crate::parser::{parse, parse_settings};
use verbatim::{Marker, Markers};

pub use decls::TreeDecls;

mod canon;
mod decls;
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
#[cfg(any(test, feature = "testutil"))]
pub fn format(src: &str, agents: &'static [AgentDecl]) -> Result<String, FormatError> {
    // The one file is the whole tree it can see.
    let decls = TreeDecls::new(&[(ALONE.to_owned(), src.to_owned())]);
    format_in(src, agents, false, &|name| decls.body_may_name(ALONE, name))
}

/// The path `format` indexes its one file at.
#[cfg(any(test, feature = "testutil"))]
const ALONE: &str = "main.afk";

/// The canonical text of package file `src`, a test file when `test`, whose constants are left
/// as written: a test file may hold no settings body. A struct literal becomes a settings body
/// only where `body_may_name` says its struct's name may head one.
pub(crate) fn format_in(
    src: &str,
    agents: &'static [AgentDecl],
    test: bool,
    body_may_name: &dyn Fn(&QName) -> bool,
) -> Result<String, FormatError> {
    let parsed = parse(src, agents);
    if !parsed.diagnostics.is_empty() {
        return Err(FormatError::Syntax(parsed.diagnostics));
    }
    let mut file = parsed.file;
    canon::apply(&mut file, src, &Markers::new(src), test, body_may_name);
    let out = print::file(&file, src);

    let reparsed = parse(&out, agents);
    if !reparsed.diagnostics.is_empty() {
        return Err(unsound("does not parse"));
    }
    if !shape::same(&file, &reparsed.file) {
        return Err(unsound("parses to a different tree"));
    }
    let mut again = reparsed.file;
    canon::apply(&mut again, &out, &Markers::new(&out), test, body_may_name);
    if print::file(&again, &out) != out {
        return Err(unsound("prints differently a second time"));
    }
    same_comments(src, &out)?;
    Ok(out)
}

/// The lines of the expression statement of a test block in package file `src` that starts at
/// `at.start`, as `format` prints them: the first line indented as the statement is, and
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
    canon::apply(&mut file, src, &Markers::new(src), false, &|_| false);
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

/// What `needless_returns` reports for package file `src`. A file that does not parse,
/// which [`fn@format`] refuses, is read off the tree the parser recovers, so its procs are
/// found all the same.
#[cfg(any(test, feature = "testutil"))]
#[must_use]
pub fn droppable_returns(src: &str) -> Vec<Span> {
    // Only the tree is read, and the agent kinds feed only a syntax error's hint.
    needless_returns(&parse(src, &[]).file, src)
}

/// Where each `return` `format` drops is written, in `file`, the tree of package file
/// `src`: one that ends the body of a proc of one return type, whose value the body returns
/// without it, or a bare one that ends a declared proc that returns nothing (reference
/// §4.8). `file` is left as it is; the printer's own pass runs on a copy.
pub(crate) fn needless_returns(file: &ast::File, src: &str) -> Vec<Span> {
    // The pass drops only a `return` statement, so a file that never writes the word has
    // none to find; the copy below, of every literal the file holds, is not made for it.
    if !src.contains("return") {
        return Vec::new();
    }
    let mut file = file.clone();
    canon::apply(&mut file, src, &Markers::new(src), false, &|_| false)
}

/// `afk lint`'s `fmt-marker` findings in package file `src`: each `// fmt: off` and
/// `// fmt: on` `format` reads as a plain comment, in source order. That is a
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
    canon::apply(&mut file, src, &markers, false, &|_| false);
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
                    format!("`{text}` is among the imports, which afk fmt always sorts"),
                )
                .hint("put it after the last import")
            } else {
                Diagnostic::warning(
                    Lint::FmtMarker,
                    span,
                    format!("`{text}` is inside an expression, where afk fmt does not read it"),
                )
                .hint(
                    "put it on a line of its own between two statements, settings, \
                     declarations, list items or map entries",
                )
            }
        })
        .collect()
}

/// What `afk lint` reads of one package file to report only the constants `format`
/// rewrites as a settings body (§5.3): the file's `// fmt: off` and `// fmt: on` markers, and
/// which of its items lie between a pair. Read once per file, so judging each of its
/// constants costs no more than a look.
pub(crate) struct BodyRewrites {
    markers: Markers,
    /// Whether each item of the file is kept as written.
    kept: Vec<bool>,
}

impl BodyRewrites {
    /// What `file`, the tree of package file `src`, reads.
    pub(crate) fn new(file: &ast::File, src: &str) -> Self {
        let markers = Markers::new(src);
        let kept = canon::kept_items(file, &markers);
        Self { markers, kept }
    }

    /// Whether `format` rewrites `decl`, a top-level constant of `file`, as a settings
    /// body when it can name the struct its literal does: the constant's item is not inside
    /// a `// fmt: off` stretch, and its value is a struct literal that reads back as a body,
    /// with no `// fmt: off` or `// fmt: on` inside it and no code for a field value.
    pub(crate) fn rewrites(&self, file: &ast::File, decl: &ast::Decl) -> bool {
        let at = file
            .items
            .partition_point(|item| item.span().start < decl.span.start);
        let is_it =
            matches!(file.items.get(at), Some(Item::Decl(found)) if std::ptr::eq(found, decl));
        let ast::DeclValue::Const(value) = &decl.value else {
            return false;
        };
        is_it
            && !self.kept.get(at).copied().unwrap_or(true)
            && canon::literal_reads_as_body(value, &self.markers)
    }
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
