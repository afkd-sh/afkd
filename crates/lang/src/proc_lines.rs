//! The `too-many-lines` lint (reference §16.4): a proc's body holds at most [`MAX_PROC_LINES`]
//! lines of code, as clippy's `too_many_lines` holds a function, since a reader has to hold a
//! long body whole to follow any of it. Counted are the lines between the body's opening and
//! closing brace that hold a token: a blank line and a line of nothing but a comment hold none.
//! A string literal counts as the one line it opens on, since a prompt or a script held in a
//! proc is text to read, not steps to follow. Every other token counts each line it spans.
//!
//! A declared proc, top-level or local, and a code slot written in place are each held to the
//! cap, and a proc nested in another counts toward the outer one as well.

use crate::ast::{Block, File, Ident, Proc, Slot};
use crate::diag::{Diagnostic, Lint, SourceFile};
use crate::lexer::{self, TokenKind};
use crate::proc_walk::{self, ProcVisitor};

/// The most lines of code a proc's body holds, as clippy's `too_many_lines` allows a function.
const MAX_PROC_LINES: usize = 100;

/// Every proc and code slot in `file`, whose text `source` holds, with a body over
/// [`MAX_PROC_LINES`] lines of code, in source order, each at its name or its slot's key.
#[must_use]
pub(crate) fn check(file: &File, source: &SourceFile) -> Vec<Diagnostic> {
    let mut long = LongBodies {
        source,
        lines: None,
        found: Vec::new(),
    };
    proc_walk::walk(file, &mut long);
    long.found
}

/// The walk's state: the file's text, its code lines once a body is long enough to need them,
/// and the findings so far.
struct LongBodies<'s> {
    source: &'s SourceFile,
    lines: Option<CodeLines>,
    found: Vec<Diagnostic>,
}

impl LongBodies<'_> {
    /// Reports `body`, named `name`, when it holds more than [`MAX_PROC_LINES`] lines of code.
    /// A body that spans no more lines than that between its braces cannot, so the file is
    /// lexed only for one that does, and once.
    fn body(&mut self, name: &Ident, body: &Block) {
        if !body.closed {
            return;
        }
        let open = self.source.line(body.span.start);
        let close = self.source.line(body.span.end.saturating_sub(1));
        if close.saturating_sub(open) <= MAX_PROC_LINES + 1 {
            return;
        }
        let source = self.source;
        let lines = self
            .lines
            .get_or_insert_with(|| CodeLines::new(source))
            .between(open, close);
        if lines > MAX_PROC_LINES {
            self.found.push(
                Diagnostic::warning(
                    Lint::TooManyLines,
                    name.span,
                    format!(
                        "`{}` is {lines} lines long, and a proc reads best at \
                         {MAX_PROC_LINES} or fewer",
                        name.name
                    ),
                )
                .hint("split it into procs that each do one step"),
            );
        }
    }
}

impl ProcVisitor for LongBodies<'_> {
    fn proc(&mut self, name: &Ident, proc: &Proc) {
        self.body(name, &proc.body);
    }

    fn slot(&mut self, key: &Ident, slot: &Slot) {
        self.body(key, &slot.body);
    }
}

/// Which lines of a file hold code, as a running count: `before[n]` is how many of lines
/// `1..n` do, so a range's count is one subtraction.
struct CodeLines {
    before: Vec<usize>,
}

impl CodeLines {
    /// Lexes `source` and marks each line a token sits on: a string literal's opening line
    /// alone, every line another token spans.
    fn new(source: &SourceFile) -> Self {
        let last = source.line(source.text().len());
        let mut code = vec![false; last + 1];
        // The tokens come in order, so each line is found from the one before it.
        let mut at = 1;
        for token in lexer::lex(source.text()).tokens {
            let (first, end) = match token.kind {
                TokenKind::Newline | TokenKind::Eof => continue,
                TokenKind::Str(_) | TokenKind::Fenced(_) => {
                    let first = source.line_from(at, token.span.start);
                    (first, first)
                }
                _ => {
                    let first = source.line_from(at, token.span.start);
                    let end = token.span.end.saturating_sub(1).max(token.span.start);
                    (first, source.line_from(first, end))
                }
            };
            at = end;
            for line in &mut code[first..=end] {
                *line = true;
            }
        }
        let mut before = Vec::with_capacity(code.len() + 1);
        let mut count = 0;
        before.push(0);
        for held in code {
            count += usize::from(held);
            before.push(count);
        }
        Self { before }
    }

    /// How many of the lines strictly between line `open` and line `close` hold code.
    fn between(&self, open: usize, close: usize) -> usize {
        self.before[close] - self.before[open + 1]
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;
    use crate::parser::parse;

    /// The `too-many-lines` findings in `text`, each as `(line, message)`.
    fn findings(text: &str) -> Vec<(usize, String)> {
        let source = SourceFile::new("daemon.afk", text);
        let parsed = parse(text, crate::agent::fixture());
        assert!(
            parsed.diagnostics.is_empty(),
            "the fixture parses: {:?}",
            parsed.diagnostics
        );
        check(&parsed.file, &source)
            .into_iter()
            .map(|d| (source.line(d.span.start), d.message))
            .collect()
    }

    /// `count` lines of realistic code, each indented by `indent`.
    fn steps(count: usize, indent: &str) -> String {
        (0..count).fold(String::new(), |mut text, i| {
            let _ = writeln!(text, "{indent}$ echo \"steg {i} — 日本\"");
            text
        })
    }

    fn long(name: &str, lines: usize) -> String {
        format!("`{name}` is {lines} lines long, and a proc reads best at 100 or fewer")
    }

    #[test]
    fn a_slot_is_held_at_its_key() {
        let text = format!(
            "import \"afkd\"; import \"svc:manual\"\n\nnotes :: service(manual) {{\n  \
             on_run proc(run: afkd.Run) {{\n{}  }}\n}}\n",
            steps(101, "    ")
        );
        assert_eq!(findings(&text), vec![(4, long("on_run", 101))]);
    }

    #[test]
    fn a_continued_shell_line_counts_each_line() {
        // 98 one-line steps and one `$` line over three: 101.
        let text = format!(
            "deploy :: proc() {{\n{}  $ rsync --archive \\\n    --compress \\\n    /srv/日本 /mnt\n}}\n",
            steps(98, "  ")
        );
        assert_eq!(findings(&text), vec![(1, long("deploy", 101))]);
    }

    #[test]
    fn a_prompt_counts_as_the_line_it_opens_on() {
        // A 50-line prompt with an interpolation, its closer on a line of its own as a
        // backtick string's always is: the opener's line counts and no other.
        let prompt = (0..50).fold(String::new(), |mut text, i| {
            let _ = writeln!(text, "    行 {i}: #{{1 + 1}}");
            text
        });
        let consult = |count: usize| {
            format!(
                "consult :: proc() -> str {{\n{}  `\n{prompt}    `\n}}\n",
                steps(count, "  ")
            )
        };
        assert_eq!(
            findings(&consult(99)),
            vec![],
            "99 steps and the opener: 100"
        );
        assert_eq!(findings(&consult(100)), vec![(1, long("consult", 101))]);
    }

    #[test]
    fn only_the_lines_between_the_braces_count() {
        // 100 steps and five blank lines, with code on the brace lines themselves: those lines
        // are not between. The blank lines take the body past the span a count is skipped for.
        let text = format!(
            "deploy :: proc() {{ a := 1\n\n\n{}\n\n\n  z := 2 }}\n",
            steps(100, "  ")
        );
        assert_eq!(findings(&text), vec![]);
    }

    #[test]
    fn a_short_body_is_never_lexed() {
        let text = format!("deploy :: proc() {{\n{}}}\n", steps(100, "  "));
        let source = SourceFile::new("daemon.afk", text.as_str());
        let parsed = parse(&text, crate::agent::fixture());
        let mut long = LongBodies {
            source: &source,
            lines: None,
            found: Vec::new(),
        };
        proc_walk::walk(&parsed.file, &mut long);
        assert!(long.found.is_empty(), "{:?}", long.found);
        assert!(
            long.lines.is_none(),
            "a body of 100 lines needs no code lines"
        );
    }
}
