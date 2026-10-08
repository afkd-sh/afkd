//! The canonical printer (lang-v2 §23 `afkd fmt`): a file that parses clean, back as
//! the one style afkd writes.
//!
//! [`format`] parses a package file, settles the spellings the spec leaves to the
//! formatter (`canon`), prints the tree with its comments and blank lines (`print`,
//! over the document IR of `doc`), and checks the result before handing it back:
//! - **Layout.** Two-space indent; at most one blank line in a row, none at the start
//!   or end of a block; one blank line between top-level declarations of different
//!   kinds (a constant, a struct, a proc, each definition kind, the `daemon` block),
//!   the author's otherwise. One blank line around each code slot in a
//!   settings body, between two slots and between a slot and a setting; the author's,
//!   capped at one, between settings. The imports come first, packages then plugins,
//!   each sorted, then one blank line; a comment before an import travels with it, but
//!   the first import's comments up to its last blank line are the file's header and
//!   stay on top.
//! - **Alignment.** In a run of consecutive one-line items, with no blank line or
//!   own-line comment between them, settings align their values, constants their `::`,
//!   and trailing comments start in one column. A setting holding a block, a slot or a
//!   nested body ends a run.
//! - **Spacing.** A space around binary operators, `::`, `:=`, `=`, `<-` and `->`,
//!   after commas, and inside list brackets and map and struct literal braces
//!   (`[ "a" ]`, `{ k: v }`, `Repo{ a: 1 }`); `[ ]` and `{ }` when empty, `Repo{}`
//!   for an empty literal. None inside call parentheses, and none in a named argument,
//!   `name=value`.
//! - **Wrapping.** A list, map, argument list, struct literal or parameter list stays
//!   on one line when it fits in 100 columns and holds no comment; otherwise one item
//!   per line, each ending in `,`. Fit is measured without alignment padding or trailing
//!   comments, so alignment never changes a line's layout. Operator chains and strings
//!   never break.
//! - **Settings lists.** A setting's list prints bare, `paths "docs", "README.md"`,
//!   and a list of one as its item; wrapped, one item per line under the first, every
//!   line but the last ending in `,`, blank lines between items dropped as in a code
//!   list. The empty list prints `[ ]`, and a list keeps its brackets where the bare
//!   form would not read back: a list or map as its one item, a comment on a list of one
//!   or before the first item, a map first, or a backtick string ending an item before
//!   the last.
//! - **Short blocks.** A code block or settings body with one statement or setting, as
//!   a struct with its fields and an enum with its members, stays on one line when the
//!   author wrote it on one, it holds no comment, and it fits; otherwise one per line.
//! - **The two spellings.** A parameter default prints `name := value`, its type
//!   dropped where the value's syntax or a constant of the same file gives exactly it
//!   (an enum value, an empty list, an int under `float`, or a type only the checker
//!   knows, from another file or `env.get(…)`, stays `name: T = value`); a quoted map key
//!   that is an identifier, not a keyword, prints unquoted.
//! - **`sh` as `$`.** An `sh("…")` call that is the whole right side of `:=`, `=` or a
//!   one-value `return` prints as the `$` value that runs the same command, when its one
//!   argument is a plain `"…"` string a `$` line spells the same (no `#{…}`, control
//!   character, edge blank or trailing `\`). A call with options, another argument, or a
//!   comment inside it stays, and so does a bare `sh("…")` statement, which a `$` line
//!   would make fail the run (§7.9); a comment after it moves to the line above, and a
//!   one-line block holding it breaks, since a `$` command runs to the end of its line.
//! - **As written.** Numbers, `"…"` strings and `$` lines are copied from the source (a
//!   `$` line written for an `sh` call prints from its text); a backtick string moves
//!   with the line its opening fence is on, its content and closing fence by the same
//!   amount, which keeps its value. Whatever follows one goes
//!   on the line after its closing fence, at its opening line's indent.
//! - **Safety.** Before the text is handed back, it must parse clean to the same tree,
//!   trivia aside, print to itself again, and hold the same comments as the input; if
//!   it does not, that is a printer bug, reported as [`FormatError::Unsound`], and
//!   nothing is written.

mod canon;
mod doc;
mod print;
mod shape;

use std::fmt;

use crate::diag::Diagnostic;
use crate::lexer::lex;
use crate::parser::{parse, parse_settings};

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
            FormatError::Syntax(diagnostics) => {
                write!(f, "the file has {} syntax error(s)", diagnostics.len())
            }
            FormatError::Unsound(check) => write!(f, "the formatted text {check}"),
        }
    }
}

impl std::error::Error for FormatError {}

/// A package file's canonical text.
pub fn format(src: &str) -> Result<String, FormatError> {
    let parsed = parse(src);
    if !parsed.diagnostics.is_empty() {
        return Err(FormatError::Syntax(parsed.diagnostics));
    }
    let mut file = parsed.file;
    canon::apply(&mut file);
    let out = print::file(&file, src);

    let reparsed = parse(&out);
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

/// A settings file's canonical text: `top.afkd` or a plugin config file.
pub fn format_settings(src: &str) -> Result<String, FormatError> {
    let parsed = parse_settings(src);
    if !parsed.diagnostics.is_empty() {
        return Err(FormatError::Syntax(parsed.diagnostics));
    }
    let mut body = parsed.body;
    canon::apply_settings(&mut body);
    let out = print::settings(&body, src);

    let reparsed = parse_settings(&out);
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
    FormatError::Unsound(check.to_string())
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
    match comments(src) == comments(out) {
        true => Ok(()),
        false => Err(unsound("loses or repeats a comment")),
    }
}
