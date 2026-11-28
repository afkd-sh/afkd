//! The v2 lexer (reference §1, §4.10). [`lex`] turns one file's text into
//! [`Token`]s with byte [`Span`]s and collects every lexical error rather than stopping
//! at the first. A malformed literal still yields one [`TokenKind::Invalid`], so the
//! parser sees one operand where the user wrote one and nothing cascades. Comments become
//! no token but are recorded for the parser's trivia; the decisions the spec leaves to
//! the lexer are pinned by its tests.

use std::cell::Cell;
use std::fmt::Write as _;

use crate::ast::BinaryOp;
use crate::diag::{Diagnostic, Span};
use crate::float::Float;
use crate::parser::{nesting_too_deep, MAX_DEPTH};

/// One lexed token and the bytes it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// What was lexed.
    pub kind: TokenKind,
    /// Where: `&src[span.start..span.end]` is the token's source text.
    pub span: Span,
}

/// The kinds of token v2 has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    /// `[A-Za-z_][A-Za-z0-9_]*` that is not a keyword.
    Ident(String),
    /// A word from §2.5's Keywords row.
    Kw(Keyword),
    /// A decimal integer, `_` separators removed.
    Int(i64),
    /// A decimal float, `_` separators removed.
    Float(Float),
    /// One or more number-and-unit parts: `500ms`, `1h30m`.
    Duration {
        /// The literal's length in `unit`: `1h30m` is 90. At most `i64::MAX`
        /// milliseconds; a longer literal is an error.
        value: u64,
        /// The smallest unit written.
        unit: DurationUnit,
    },
    /// A `"…"` string, escapes resolved.
    Str(Vec<Segment>),
    /// A backtick string, dedented by its closing fence, the newlines after the opener
    /// and before the closer dropped.
    Fenced(Vec<Segment>),
    /// A `$` line: the raw text after `$` and its blanks, continuations included. After
    /// [`TokenKind::ShellOptions`], the raw text after their `)` and its blanks.
    Shell(Vec<Segment>),
    /// The `$(…)` of a `$` line that takes options (§7.11): the tokens between the `$(` and
    /// the `)` that closes it, a [`TokenKind::Shell`] always following.
    ShellOptions(Interp),
    /// `::`
    ColonColon,
    /// `:=`
    ColonEq,
    /// An operator written before `=` (`+=`, `-=`, `*=`, `/=`, `&&=`, `||=`, `??=`), read
    /// only to report it (reference §4.4).
    OpEq(BinaryOp),
    /// `->`
    Arrow,
    /// `<-`, read only to report an arrow written for an agent's call (§3.7).
    LArrow,
    /// `=>`, between a match arm's pattern and its statement (§7.12).
    FatArrow,
    /// `??`
    QuestionQuestion,
    /// `?`, the optional type's suffix (`str?`).
    Question,
    /// `!`
    Bang,
    /// `&&`
    AndAnd,
    /// `||`
    OrOr,
    /// `~`: a jitter range's separator in a setting's value, or the named-only
    /// parameter marker (§2.6, §8.1).
    Tilde,
    /// `..<`
    DotDotLt,
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `[`
    LBracket,
    /// `]`
    RBracket,
    /// `{`
    LBrace,
    /// `}`
    RBrace,
    /// `,`
    Comma,
    /// `;`
    Semi,
    /// `:`
    Colon,
    /// `.`
    Dot,
    /// `=`
    Eq,
    /// `==`
    EqEq,
    /// `!=`
    BangEq,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
    /// `+`
    Plus,
    /// `-`
    Minus,
    /// `*`
    Star,
    /// `/`
    Slash,
    /// `|`, read only to report a set of strings written as a type.
    Pipe,
    /// `|>`, which hands its left side to the call on its right (§6.8).
    PipeGt,
    /// A significant line end (§2.3).
    Newline,
    /// Stands in for a malformed literal or stray character already diagnosed.
    Invalid,
    /// End of input; always the last token.
    Eof,
}

/// The reserved words of §2.5's Keywords row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Keyword {
    /// `package`
    Package,
    /// `import`
    Import,
    /// `proc`
    Proc,
    /// `if`
    If,
    /// `else`
    Else,
    /// `for`
    For,
    /// `in`
    In,
    /// `return`
    Return,
    /// `break`
    Break,
    /// `continue`
    Continue,
    /// `with`
    With,
    /// `jailed`
    Jailed,
    /// `parallel`
    Parallel,
    /// `struct`
    Struct,
    /// `enum`
    Enum,
    /// `schema`
    Schema,
    /// `true`
    True,
    /// `false`
    False,
    /// `nil`
    Nil,
    /// `self`
    SelfKw,
    /// `mut`
    Mut,
    /// `ask`
    Ask,
}

impl Keyword {
    /// Every keyword, in §2.5's order.
    pub const ALL: [Self; 22] = [
        Self::Package,
        Self::Import,
        Self::Proc,
        Self::If,
        Self::Else,
        Self::For,
        Self::In,
        Self::Return,
        Self::Break,
        Self::Continue,
        Self::With,
        Self::Jailed,
        Self::Parallel,
        Self::Struct,
        Self::Enum,
        Self::Schema,
        Self::True,
        Self::False,
        Self::Nil,
        Self::SelfKw,
        Self::Mut,
        Self::Ask,
    ];

    /// The keyword's spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Package => "package",
            Self::Import => "import",
            Self::Proc => "proc",
            Self::If => "if",
            Self::Else => "else",
            Self::For => "for",
            Self::In => "in",
            Self::Return => "return",
            Self::Break => "break",
            Self::Continue => "continue",
            Self::With => "with",
            Self::Jailed => "jailed",
            Self::Parallel => "parallel",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Schema => "schema",
            Self::True => "true",
            Self::False => "false",
            Self::Nil => "nil",
            Self::SelfKw => "self",
            Self::Mut => "mut",
            Self::Ask => "ask",
        }
    }

    /// The keyword spelled `word`, if it is one.
    #[must_use]
    pub fn from_word(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kw| kw.as_str() == word)
    }
}

/// A duration's unit (§2.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DurationUnit {
    /// `ms`
    Ms,
    /// `s`
    S,
    /// `m`
    M,
    /// `h`
    H,
    /// `d`, 24 hours
    D,
}

impl DurationUnit {
    /// The order a compound literal writes its parts in.
    const LARGEST_FIRST: [Self; 5] = [Self::D, Self::H, Self::M, Self::S, Self::Ms];

    /// The unit's spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ms => "ms",
            Self::S => "s",
            Self::M => "m",
            Self::H => "h",
            Self::D => "d",
        }
    }

    /// Milliseconds in one of this unit.
    #[must_use]
    pub fn millis(self) -> u64 {
        match self {
            Self::Ms => 1,
            Self::S => 1_000,
            Self::M => 60_000,
            Self::H => 3_600_000,
            Self::D => 86_400_000,
        }
    }

    /// The milliseconds in `value` of this unit, a [`TokenKind::Duration`]'s length.
    /// The lexer bounds a duration literal by `i64::MAX` milliseconds, so it fits.
    ///
    /// # Panics
    ///
    /// Panics if `value` of this unit is more than `i64::MAX` milliseconds.
    #[must_use]
    pub fn literal_millis(self, value: u64) -> i64 {
        value
            .checked_mul(self.millis())
            .and_then(|ms| i64::try_from(ms).ok())
            .expect("the lexer bounds a duration literal by `i64::MAX` milliseconds")
    }

    /// The unit spelled `word`, if it is one.
    fn from_word(word: &str) -> Option<Self> {
        Self::LARGEST_FIRST
            .into_iter()
            .find(|unit| unit.as_str() == word)
    }
}

/// A piece of an interpolating string: literal text or one `#{…}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    /// Literal text, escapes (and `##{`) already resolved.
    Text(String),
    /// A `#{…}` interpolation.
    Interp(Interp),
}

/// One `#{…}`, or a `$` line's `$(…)`: the tokens between its opener and its closer, and the
/// span of the whole thing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interp {
    /// The tokens inside, without the `#{` or `$(` and the closing `}` or `)`; no `Newline`
    /// or `Eof`.
    pub tokens: Vec<Token>,
    /// From the opener through its closer (or where an unterminated one stopped).
    pub span: Span,
}

/// What [`lex`] returns: every token, and every lexical error, in source order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lexed {
    /// The tokens, ending in [`TokenKind::Eof`].
    pub tokens: Vec<Token>,
    /// Every lexical error in the file, ordered by where it starts.
    pub diagnostics: Vec<Diagnostic>,
    /// Every comment, in source order: a `//` to its line end, without a CRLF's `\r`,
    /// or a `/* */` with the pairs nested in it, running to the end of the file if it
    /// never closes.
    pub comments: Vec<Span>,
    /// A `#{…}` nested deeper than [`MAX_DEPTH`] is reported among `diagnostics`, so the
    /// parser reports no second "nesting deeper than".
    pub too_deep: bool,
}

/// Lexes one file's text.
#[must_use]
pub fn lex(src: &str) -> Lexed {
    let mut lexer = Lexer::new(src, 0, src.len(), 0, None);
    lexer.run();
    let end = src.len();
    lexer.tokens.push(Token {
        kind: TokenKind::Eof,
        span: Span::new(end, end),
    });
    // A `#{…}` lexes its own diagnostics, and they land after its string's.
    lexer.diags.sort_by_key(|d| d.span.start);
    Lexed {
        tokens: lexer.tokens,
        diagnostics: lexer.diags,
        comments: lexer.comments,
        too_deep: lexer.too_deep,
    }
}

/// The lines of `gap`, text that holds only blanks and comments, such as what lies
/// between a match arm's `=>` and its statement (§4.14). It splits at each `\n` outside a
/// comment, so one inside a `/* */` ends no line, the way a comment holds no token. A
/// `/* */` that spans lines is a line end where it closes (§2.3, the lexer's `Newline`),
/// so when no `\n` outside a comment is there, it leaves an empty second line. The
/// number of line breaks is one less than the lines.
pub(crate) fn gap_lines(gap: &str) -> Vec<&str> {
    let bytes = gap.as_bytes();
    let mut lines = Vec::new();
    let (mut from, mut i, mut spans_lines) = (0, 0, false);
    while i < bytes.len() {
        if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i..].starts_with(b"/*") {
            let mut depth = 0usize;
            while i < bytes.len() {
                if bytes[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if bytes[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    spans_lines |= bytes[i] == b'\n';
                    i += 1;
                }
            }
        } else {
            if bytes[i] == b'\n' {
                lines.push(&gap[from..i]);
                from = i + 1;
            }
            i += 1;
        }
    }
    lines.push(&gap[from..]);
    if lines.len() == 1 && spans_lines {
        lines.push("");
    }
    lines
}

/// How to fix a `$` command where a value cannot be one; the parser's misplaced `$`
/// shares it.
pub(crate) const DOLLAR_HINT: &str = "the command runs to the end of the line, so nothing can follow it: write `r := $ …` on its own line, or call `sh(…)`";

/// Horizontal blanks, and the `\r` of a CRLF line end.
const BLANKS: [char; 3] = [' ', '\t', '\r'];

struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    /// Where this lexer stops: the file's end, or for a `#{…}` or `$(…)` its line's end.
    end: usize,
    /// How many `#{…}` and `$(…)` this lexer is inside; inside one it stops at `closer`.
    depth: usize,
    /// What ends the `#{…}` or `$(…)` this lexer reads, `}` or `)`, met outside its brackets;
    /// `None` at the top level.
    closer: Option<u8>,
    /// "nesting deeper than [`MAX_DEPTH`]" has been reported.
    too_deep: bool,
    tokens: Vec<Token>,
    diags: Vec<Diagnostic>,
    /// The comments met; a `#{…}`'s are not recorded.
    comments: Vec<Span>,
    /// Open `(`, `[` and `{`, innermost last.
    brackets: Vec<u8>,
    /// Nothing but blanks and comments since the last `\n` (or the start of the file).
    line_start: bool,
    /// A `{` or `;` was met since the last `\n`, so a statement here does not start
    /// its line.
    mid_statement: bool,
    /// The last line [`Lexer::line_end`] found, as `(from, end)`: no `\n` sits in
    /// `from..end`, so a line end asked for anywhere in it is `end` without a scan, and
    /// a line of many strings is read once.
    line: Cell<(usize, usize)>,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str, pos: usize, end: usize, depth: usize, closer: Option<u8>) -> Self {
        let interp = depth > 0;
        Self {
            src,
            bytes: src.as_bytes(),
            pos,
            end,
            depth,
            closer,
            too_deep: false,
            tokens: Vec::new(),
            diags: Vec::new(),
            comments: Vec::new(),
            brackets: Vec::new(),
            line_start: !interp,
            mid_statement: false,
            // A `#{…}` ends with its line, so its whole range is that line.
            line: Cell::new(if interp { (pos, end) } else { (end, end) }),
        }
    }

    /// Lexes up to `end`, or for a `#{…}` or `$(…)` up to its closer or line end. Returns
    /// whether a `#{…}` or `$(…)` found its closer (always `false` at the top level).
    fn run(&mut self) -> bool {
        while self.pos < self.end {
            let b = self.bytes[self.pos];
            if self.in_interp() {
                if b == b'\n' {
                    return false;
                }
                if Some(b) == self.closer && self.brackets.is_empty() {
                    self.pos += 1;
                    return true;
                }
            }
            self.step(b);
        }
        false
    }

    /// Whether this lexer reads the inside of a `#{…}` or a `$(…)`.
    fn in_interp(&self) -> bool {
        self.depth > 0
    }

    fn step(&mut self, b: u8) {
        let start = self.pos;
        match b {
            b'\n' => {
                self.pos += 1;
                self.newline(Span::new(start, self.pos));
                self.line_start = true;
                self.mid_statement = false;
            }
            b' ' | b'\t' | b'\r' => self.pos += 1,
            b'#' if start == 0 && self.at("#!") => self.pos = self.line_end(start),
            b'#' => self.hash(start),
            b'/' if self.at("//") => {
                self.pos = self.line_end(start);
                let text = &self.src[start..self.pos];
                let end = text
                    .strip_suffix('\r')
                    .map_or(self.pos, |t| start + t.len());
                self.comment(Span::new(start, end));
            }
            b'/' if self.at("/*") => self.block_comment(start),
            b'$' => self.shell_line(start),
            b'"' => self.string(start),
            b'`' => self.fenced(start),
            b'0'..=b'9' => self.number(start),
            b'A'..=b'Z' | b'a'..=b'z' | b'_' => self.word(start),
            b'\\' => {
                self.pos += 1;
                self.diags.push(
                    Diagnostic::error(
                        Span::new(start, self.pos),
                        "`\\` continues a line only on a `$` line",
                    )
                    .hint("wrap an expression that spans lines in parentheses"),
                );
            }
            _ => self.punct(start, b),
        }
    }

    /// Whether the text at `pos` starts with `s`. Byte-wise, so it is safe at any
    /// offset, even inside a multi-byte character.
    fn at(&self, s: &str) -> bool {
        self.bytes[self.pos..self.end].starts_with(s.as_bytes())
    }

    /// The offset of the `\n` ending the line `from` is on, or `end`.
    fn line_end(&self, from: usize) -> usize {
        let (start, end) = self.line.get();
        if (start..=end).contains(&from) {
            return end;
        }
        let end = self.scan(from, |b| b != b'\n');
        self.line.set((from, end));
        end
    }

    /// The first offset from `from` whose byte `keep` rejects, or `end`.
    fn scan(&self, from: usize, keep: impl Fn(u8) -> bool) -> usize {
        self.bytes[from..self.end]
            .iter()
            .position(|&b| !keep(b))
            .map_or(self.end, |i| from + i)
    }

    /// Pushes a token spanning `start..pos`.
    fn push(&mut self, kind: TokenKind, start: usize) {
        self.tokens.push(Token {
            kind,
            span: Span::new(start, self.pos),
        });
        self.line_start = false;
    }

    /// A line end, significant unless inside `(` or `[` (§2.3), and never leading the
    /// file or following another `Newline`. A `|>` that starts the next line takes it back
    /// in [`Lexer::punct`], so the line it starts continues this one.
    fn newline(&mut self, span: Span) {
        let significant = matches!(self.brackets.last(), None | Some(b'{'));
        let after_token = self
            .tokens
            .last()
            .is_some_and(|t| t.kind != TokenKind::Newline);
        if significant && after_token {
            self.tokens.push(Token {
                kind: TokenKind::Newline,
                span,
            });
        }
    }

    /// Pops back to the innermost `opener`, dropping any unclosed brackets inside it; a
    /// closer with no opener changes nothing.
    fn close(&mut self, opener: u8) {
        if let Some(i) = self.brackets.iter().rposition(|&b| b == opener) {
            self.brackets.drain(i..);
        }
    }

    /// A `#` outside a string: v1's comment, or a `#!` off line 1. Skipped to end of
    /// line like the comment it was meant to be, so the rest of it raises nothing.
    fn hash(&mut self, start: usize) {
        let diag = if self.at("#!") {
            Diagnostic::error(
                Span::new(start, start + 2),
                "`#!` is only allowed as the first line of a file",
            )
            .hint("delete it; only line 1 may start with `#!`")
        } else {
            Diagnostic::error(Span::new(start, start + 1), "`#` does not start a comment")
                .hint("use `//`")
        };
        self.diags.push(diag);
        self.pos = self.line_end(start);
    }

    /// Records a comment, unless inside a `#{…}`, whose text is its string's.
    fn comment(&mut self, span: Span) {
        if !self.in_interp() {
            self.comments.push(span);
        }
    }

    /// A nesting `/* … */`, counted as one newline if it spans lines.
    fn block_comment(&mut self, start: usize) {
        let mut depth = 0usize;
        let mut spans_lines = false;
        while self.pos < self.end {
            if self.at("/*") {
                depth += 1;
                self.pos += 2;
            } else if self.at("*/") {
                depth -= 1;
                self.pos += 2;
                if depth == 0 {
                    self.comment(Span::new(start, self.pos));
                    if spans_lines {
                        self.newline(Span::new(start, self.pos));
                    }
                    return;
                }
            } else {
                spans_lines |= self.bytes[self.pos] == b'\n';
                self.pos += 1;
            }
        }
        self.comment(Span::new(start, self.pos));
        self.diags.push(
            Diagnostic::error(Span::new(start, start + 2), "unterminated block comment")
                .hint("close it with `*/`; block comments nest, so every `/*` needs one"),
        );
    }

    /// A `$` command (§7.11): its options, when a `(` follows the `$` at once, then the rest
    /// of the line raw, plus every line a trailing `\` continues. The `\` and the newline stay
    /// in the text; the shell reads them.
    fn shell_line(&mut self, start: usize) {
        if !self.line_start && !self.after_assignment() {
            self.diags.push(
                Diagnostic::error(
                    Span::new(start, start + 1),
                    "a `$` command must start its line or follow `:=`, `=`, `return` or `=>`",
                )
                .hint(DOLLAR_HINT),
            );
        }
        let mut from = start + 1;
        let options = self.bytes.get(from) == Some(&b'(') && self.depth + 1 < MAX_DEPTH;
        if options {
            // Unclosed, they ran to the line's end and left no command to read; the lines a
            // trailing `\` continues are the command's, so they are skipped, not read as code.
            let Some(end) = self.shell_options(start) else {
                let mut line = start;
                self.pos = loop {
                    let (end, _, continues) = self.continued_line(line);
                    if !continues {
                        break end;
                    }
                    line = end + 1;
                };
                self.tokens.push(Token {
                    kind: TokenKind::Shell(Vec::new()),
                    span: Span::new(self.pos, self.pos),
                });
                self.line_start = false;
                return;
            };
            from = end;
        }
        self.pos = self.scan(from, |b| b == b' ' || b == b'\t');
        let mut segments = Vec::new();
        let body_end = loop {
            let (end, text_end, continues) = self.continued_line(self.pos);
            self.text_run(self.pos, text_end, &mut segments);
            if !continues {
                self.pos = end;
                break text_end;
            }
            push_text(&mut segments, "\n");
            self.pos = end + 1;
        };
        if segments.is_empty() {
            let hint = if options {
                "write the command after the options, as in `$(timeout=1h) make test`"
            } else {
                "write the command after `$`, as in `$ make test`"
            };
            self.diags.push(
                Diagnostic::error(Span::new(start, start + 1), "a `$` line needs a command")
                    .hint(hint),
            );
        }
        // After options the token starts at their `)`'s end; their token holds the `$`.
        let token_start = if options { from } else { start };
        self.tokens.push(Token {
            kind: TokenKind::Shell(segments),
            span: Span::new(token_start, body_end),
        });
        self.line_start = false;
    }

    /// The line of a `$` command holding `from`: where it ends, where its text ends, a CRLF's
    /// `\r` left out, and whether a trailing `\` continues the command onto the next line.
    fn continued_line(&self, from: usize) -> (usize, usize, bool) {
        let end = self.line_end(from);
        let line = self.src[from..end].strip_suffix('\r');
        let text_end = line.map_or(end, |line| from + line.len());
        let continues = self.src[..text_end].ends_with('\\') && end != self.end;
        (end, text_end, continues)
    }

    /// Lexes the `$(…)` at `start` into a [`TokenKind::ShellOptions`]. Returns where its `)`
    /// ends, or `None` when it does not close on its line, which is diagnosed here.
    fn shell_options(&mut self, start: usize) -> Option<usize> {
        let limit = self.line_end(start);
        let (tokens, end, closed) = self.nested(start, b')', limit);
        if !closed {
            self.diags.push(
                Diagnostic::error(Span::new(start, start + 2), "unterminated `$(`").hint(
                    "close the options with `)` on the `$`'s line, as in `$(timeout=1h) make`; \
                     a command that starts with a subshell is written `$ (…)`, with a blank",
                ),
            );
        }
        let span = Span::new(start, end);
        self.tokens.push(Token {
            kind: TokenKind::ShellOptions(Interp { tokens, span }),
            span,
        });
        closed.then_some(end)
    }

    /// Whether a `$` here is the whole right side of a `:=`, `=` or `return`, or the
    /// statement of a match arm, in a statement or arm that starts its own line, so the
    /// command may run to the line's end.
    fn after_assignment(&self) -> bool {
        !self.in_interp()
            && !self.mid_statement
            && matches!(self.brackets.last(), None | Some(b'{'))
            && self.tokens.last().is_some_and(|t| {
                matches!(
                    t.kind,
                    TokenKind::ColonEq
                        | TokenKind::Eq
                        | TokenKind::Kw(Keyword::Return)
                        | TokenKind::FatArrow
                )
            })
    }

    /// Splits `start..end` into text and `#{…}` segments, appending to `out`.
    fn text_run(&mut self, start: usize, end: usize, out: &mut Vec<Segment>) {
        let (mut i, mut run) = (start, start);
        while i < end {
            if self.bytes[i] != b'#' {
                i += 1;
                continue;
            }
            let rest = &self.src[i..end];
            if rest.starts_with("##{") {
                push_text(out, &self.src[run..i]);
                push_text(out, "#{");
                i += 3;
                run = i;
            } else if rest.starts_with("#{") {
                push_text(out, &self.src[run..i]);
                let (interp, _) = self.interpolation(i, end);
                i = interp.span.end;
                run = i;
                out.push(Segment::Interp(interp));
            } else {
                i += 1;
            }
        }
        push_text(out, &self.src[run..end]);
    }

    /// Lexes the `#{…}` at `start`, which must close before `limit`, its line's end.
    /// Returns it and whether it closed; an unclosed one is diagnosed here.
    fn interpolation(&mut self, start: usize, limit: usize) -> (Interp, bool) {
        let (tokens, end, closed) = if self.depth + 1 >= MAX_DEPTH {
            self.too_deep_interpolation(start, limit)
        } else {
            self.nested(start, b'}', limit)
        };
        if !closed {
            // Without its `}` the rest of the line was read as code, so whatever the
            // inner lexer made of it (the string's own closing `"` opening a new one)
            // is a cascade of this one error.
            self.diags.push(
                Diagnostic::error(Span::new(start, start + 2), "unterminated interpolation")
                    .hint("close it with `}` on the same line; `##{` writes a literal `#{`"),
            );
        }
        let interp = Interp {
            tokens,
            span: Span::new(start, end),
        };
        (interp, closed)
    }

    /// Lexes the inside of the two-byte opener at `start`, a `#{` or a `$(`, up to the byte
    /// `until` that ends it outside its own brackets, before `limit`, its line's end. Returns
    /// its tokens, where it ends and whether it closed; an unclosed one's own diagnostics are
    /// dropped, as a cascade of the caller's.
    fn nested(&mut self, start: usize, until: u8, limit: usize) -> (Vec<Token>, usize, bool) {
        let mut inner = Lexer::new(self.src, start + 2, limit, self.depth + 1, Some(until));
        inner.too_deep = self.too_deep;
        let closed = inner.run();
        if closed {
            self.diags.append(&mut inner.diags);
            self.too_deep = inner.too_deep;
        }
        (inner.tokens, inner.pos, closed)
    }

    /// The `#{` at `start` that opens level [`MAX_DEPTH`]: its inside is one
    /// [`TokenKind::Invalid`], skipped to its `}` rather than lexed, and if it closes it
    /// is "nesting deeper than [`MAX_DEPTH`]", reported once per file. Returns its
    /// tokens, where it ends and whether it closed.
    fn too_deep_interpolation(&mut self, start: usize, limit: usize) -> (Vec<Token>, usize, bool) {
        let end = self.interpolation_end(start, limit);
        if end.is_some() && !self.too_deep {
            self.too_deep = true;
            self.diags
                .push(nesting_too_deep(Span::new(start, start + 2)));
        }
        let inside = Span::new(start + 2, end.map_or(limit, |end| end - 1));
        let tokens = vec![Token {
            kind: TokenKind::Invalid,
            span: inside,
        }];
        (tokens, end.unwrap_or(limit), end.is_some())
    }

    /// The offset just past the `}` that closes the `#{` at `start`, or `None` if it does
    /// not close before `limit`, found without lexing its inside, by the rules the lexer
    /// ends one by: strings, their escapes and their `#{…}`; brackets, a closer popping
    /// back to its opener as [`Lexer::close`] does; a `'…'` and a nesting `/* */` read
    /// whole; and a `//`, `#` or `$` running to the line's end.
    fn interpolation_end(&self, start: usize, limit: usize) -> Option<usize> {
        let bytes = &self.bytes[..limit];
        // `#` is an open `#{`, `"` an open string, and `(`, `[` and `{` the brackets open
        // in the innermost `#{`, innermost last.
        let mut open = vec![b'#'];
        let mut i = start + 2;
        while i < limit {
            let b = bytes[i];
            if open.last() == Some(&b'"') {
                match b {
                    b'"' => _ = open.pop(),
                    b'\\' => i += 1,
                    b'#' if bytes[i..].starts_with(b"##{") => i += 2,
                    b'#' if bytes[i..].starts_with(b"#{") => {
                        open.push(b'#');
                        i += 1;
                    }
                    _ => {}
                }
                i += 1;
                continue;
            }
            match b {
                b'"' | b'(' | b'[' | b'{' => open.push(b),
                b')' | b']' | b'}' => {
                    let interp = open.iter().rposition(|&o| o == b'#')?;
                    if b == b'}' && interp + 1 == open.len() {
                        open.pop();
                        if open.is_empty() {
                            return Some(i + 1);
                        }
                    } else {
                        let opener = match b {
                            b')' => b'(',
                            b']' => b'[',
                            _ => b'{',
                        };
                        if let Some(at) = open[interp..].iter().rposition(|&o| o == opener) {
                            open.drain(interp + at..);
                        }
                    }
                }
                b'\'' => {
                    if let Some(close) = bytes[i + 1..].iter().position(|&b| b == b'\'') {
                        i += 1 + close;
                    }
                }
                b'/' if bytes[i..].starts_with(b"/*") => {
                    let mut depth = 0usize;
                    loop {
                        let rest = bytes.get(i..).filter(|rest| !rest.is_empty())?;
                        if rest.starts_with(b"/*") {
                            depth += 1;
                            i += 2;
                        } else if rest.starts_with(b"*/") {
                            depth -= 1;
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                        } else {
                            i += 1;
                        }
                    }
                    continue;
                }
                b'/' if bytes[i..].starts_with(b"//") => return None,
                b'#' | b'$' => return None,
                _ => {}
            }
            i += 1;
        }
        None
    }

    /// A `"…"` string on one line, with the four escapes and interpolation.
    fn string(&mut self, start: usize) {
        let line_end = self.line_end(start);
        let mut segments = Vec::new();
        self.pos = start + 1;
        let mut run = self.pos;
        let terminated = loop {
            if self.pos >= line_end {
                push_text(&mut segments, &self.src[run..self.pos]);
                break false;
            }
            match self.bytes[self.pos] {
                b'"' => {
                    push_text(&mut segments, &self.src[run..self.pos]);
                    self.pos += 1;
                    break true;
                }
                b'\\' if self.pos + 1 < line_end => {
                    push_text(&mut segments, &self.src[run..self.pos]);
                    let c = self.src[self.pos + 1..]
                        .chars()
                        .next()
                        .expect("a character before the line end");
                    let escape = Span::new(self.pos, self.pos + 1 + c.len_utf8());
                    match c {
                        '"' => push_text(&mut segments, "\""),
                        '\\' => push_text(&mut segments, "\\"),
                        'n' => push_text(&mut segments, "\n"),
                        't' => push_text(&mut segments, "\t"),
                        _ => {
                            let raw = &self.src[escape.start..escape.end];
                            push_text(&mut segments, raw);
                            self.diags.push(
                                Diagnostic::error(escape, format!("unknown escape `{raw}`"))
                                    .hint(r#"the escapes are `\"`, `\\`, `\n` and `\t`"#),
                            );
                        }
                    }
                    self.pos = escape.end;
                    run = self.pos;
                }
                b'#' if self.at("##{") => {
                    push_text(&mut segments, &self.src[run..self.pos]);
                    push_text(&mut segments, "#{");
                    self.pos += 3;
                    run = self.pos;
                }
                b'#' if self.at("#{") => {
                    push_text(&mut segments, &self.src[run..self.pos]);
                    let (interp, closed) = self.interpolation(self.pos, line_end);
                    self.pos = interp.span.end;
                    run = self.pos;
                    segments.push(Segment::Interp(interp));
                    // An unclosed `#{` ran to the line end and is diagnosed already; the
                    // string ends with it rather than raising a second error.
                    if !closed {
                        break true;
                    }
                }
                _ => self.pos += 1,
            }
        };
        if !terminated {
            let end = self.src[..self.pos]
                .strip_suffix('\r')
                .map_or(self.pos, str::len);
            self.diags.push(
                Diagnostic::error(Span::new(start, end), "unterminated string").hint(
                    "a \"...\" string ends on its own line; use a backtick string for multi-line text",
                ),
            );
        }
        self.push(TokenKind::Str(segments), start);
    }

    /// A backtick string (§2.6): N backticks ending their line, content lines, and a
    /// line holding exactly N backticks.
    fn fenced(&mut self, start: usize) {
        let fence = Span::new(start, self.scan(start, |b| b == b'`'));
        let n = fence.end - fence.start;
        self.pos = fence.end;
        if self.in_interp() {
            let (inside, then) = match self.closer {
                Some(b')') => ("`$(...)`", "pass the local"),
                _ => ("`#{...}`", "interpolate the local"),
            };
            self.diags.push(
                Diagnostic::error(
                    fence,
                    format!("a backtick string cannot appear inside {inside}"),
                )
                .hint(format!("bind the text to a local first, then {then}")),
            );
            self.push(TokenKind::Invalid, start);
            return;
        }
        let opener_end = self.line_end(fence.end);
        let rest = &self.src[fence.end..opener_end];
        // Text after the opener is an error either way. With no closer on the line it
        // is read as the first content line, so the rest of the string lexes as written.
        let mut first_line = None;
        if !is_blank(rest) {
            if let Some(close) = run_of(rest, n) {
                self.pos = fence.end + close + n;
                self.diags.push(
                    Diagnostic::error(
                        Span::new(start, self.pos),
                        "a backtick string cannot open and close on one line",
                    )
                    .hint("use \"...\" for one line of text"),
                );
                self.push(TokenKind::Invalid, start);
                return;
            }
            self.diags.push(
                Diagnostic::error(
                    Span::new(fence.end, opener_end),
                    "an opening fence must end its line",
                )
                .hint("start the text on the next line"),
            );
            first_line = Some(fence.end..opener_end);
        }

        // The closing fence is the next line whose only content is exactly N backticks.
        let mut lines = Vec::new();
        let mut at = opener_end;
        let closer = loop {
            if at >= self.end {
                break None;
            }
            let line_start = at + 1;
            let line_end = self.line_end(line_start);
            let line = &self.src[line_start..line_end];
            let trimmed = line.trim_matches(BLANKS);
            if trimmed.len() == n && trimmed.bytes().all(|b| b == b'`') {
                let indent = line.len() - line.trim_start_matches(BLANKS).len();
                break Some((line_start, line_start + indent, line_end));
            }
            lines.push(line_start..line_end);
            at = line_end;
        };
        let Some((closer_start, fence_start, closer_end)) = closer else {
            self.pos = self.end;
            let plural = if n == 1 { "" } else { "s" };
            self.diags.push(
                Diagnostic::error(fence, "unterminated backtick string").hint(format!(
                    "close it with a line holding exactly {n} backtick{plural}"
                )),
            );
            self.push(TokenKind::Invalid, start);
            return;
        };
        let indent = &self.src[closer_start..fence_start];
        let closer = Span::new(fence_start, fence_start + n);

        let mut segments = Vec::new();
        let verbatim = first_line.into_iter().map(|line| (line, true));
        let dedented = lines.into_iter().map(|line| (line, false));
        for (i, (line, verbatim)) in verbatim.chain(dedented).enumerate() {
            if i > 0 {
                push_text(&mut segments, "\n");
            }
            // A CRLF line's `\r` is part of its line end, not its text.
            let end = line.end - usize::from(self.src[line.clone()].ends_with('\r'));
            let line = line.start..end;
            let text = &self.src[line.clone()];
            if is_blank(text) {
                continue;
            }
            let content = if verbatim {
                line.start
            } else if let Some(rest) = text.strip_prefix(indent) {
                line.end - rest.len()
            } else {
                let lead = text.len() - text.trim_start_matches(BLANKS).len();
                let first = text[lead..].chars().next().map_or(0, char::len_utf8);
                self.diags.push(
                    Diagnostic::error(
                        Span::new(line.start, line.start + lead + first),
                        "line indented less than its closing fence",
                    )
                    .hint("indent it at least as far as the closing fence")
                    .note_at(
                        "the closing fence's indentation is stripped from every line",
                        closer,
                    ),
                );
                line.start + lead
            };
            self.text_run(content, line.end, &mut segments);
        }
        self.pos = closer.end;
        self.push(TokenKind::Fenced(segments), start);
        self.pos = closer_end;
    }

    /// An integer, float or duration, or the malformed literal it was meant to be:
    /// digits and `_`, then any word characters glued on.
    fn number(&mut self, start: usize) {
        let digits_end = self.scan(start, |b| b.is_ascii_digit() || b == b'_');
        // A `.` then a letter is a field (`0.name` after a copy index) and `..<` a
        // range; after any other `.` the literal was meant to be a float.
        if self.bytes[digits_end..self.end].starts_with(b".")
            && !self.bytes[digits_end + 1..self.end]
                .first()
                .is_some_and(|&b| b == b'.' || b.is_ascii_alphabetic())
        {
            return self.float(start, digits_end);
        }
        let end = self.scan(digits_end, is_word_byte);
        self.pos = end;
        let span = Span::new(start, end);
        let literal = &self.src[start..end];
        let digits = &self.src[start..digits_end];
        let suffix = &self.src[digits_end..end];
        let invalid = |hint: String| {
            Diagnostic::error(span, format!("invalid number `{literal}`")).hint(hint)
        };

        let kind = if digits == "0" && suffix.starts_with(['x', 'X']) {
            Err(invalid("numbers are decimal; there is no hex".into()))
        } else if misplaced_underscore(digits) {
            Err(invalid(UNDERSCORE_HINT.into()))
        } else if suffix.is_empty() {
            digits
                .replace('_', "")
                .parse()
                .map(TokenKind::Int)
                .map_err(|_| invalid(format!("the largest integer is {}", i64::MAX)))
        } else {
            duration(literal).map_err(|hint| {
                Diagnostic::error(span, format!("invalid duration `{literal}`")).hint(hint)
            })
        };
        let kind = match kind {
            Ok(TokenKind::Duration { .. }) => self.spaced_duration(start, end).map_or(kind, Err),
            kind => kind,
        };
        self.push_number(kind, start);
    }

    /// The error for a well-formed duration at `start..end` that more durations follow
    /// across blanks on its line (`1h 30m`), moving past the last of them; `None`, and
    /// nothing consumed, when none does. A follower that is not a duration (`1h 30`) is
    /// left to lex on its own.
    fn spaced_duration(&mut self, start: usize, end: usize) -> Option<Diagnostic> {
        let src = self.src;
        let mut all = parts(&src[start..end]).expect("a well-formed duration has parts");
        let mut joined = end;
        loop {
            let next = self.scan(joined, |b| b == b' ' || b == b'\t');
            if next == joined
                || !self.bytes[next..self.end]
                    .first()
                    .is_some_and(u8::is_ascii_digit)
            {
                break;
            }
            let follower_end = self.scan(next, is_word_byte);
            let Ok(more) = parts(&src[next..follower_end]) else {
                break;
            };
            all.extend(more);
            joined = follower_end;
        }
        if joined == end {
            return None;
        }
        self.pos = joined;
        let literal = &src[start..joined];
        let hint = match canonical(&all) {
            Some(canonical) => format!("a duration has no spaces inside: write `{canonical}`"),
            None => TOO_LARGE_HINT.to_owned(),
        };
        Some(
            Diagnostic::error(
                Span::new(start, joined),
                format!("invalid duration `{literal}`"),
            )
            .hint(hint),
        )
    }

    /// A float, `digits_end` being the `.` after its whole part: digits and `_`, then
    /// any word characters glued on, all of it one literal.
    fn float(&mut self, start: usize, digits_end: usize) {
        let fraction_end = self.scan(digits_end + 1, |b| b.is_ascii_digit() || b == b'_');
        let end = self.scan(fraction_end, is_word_byte);
        self.pos = end;
        let span = Span::new(start, end);
        let literal = &self.src[start..end];
        let whole = &self.src[start..digits_end];
        let fraction = &self.src[digits_end + 1..fraction_end];
        let suffix = &self.src[fraction_end..end];
        let invalid = |hint: String| {
            Diagnostic::error(span, format!("invalid number `{literal}`")).hint(hint)
        };

        let kind = if misplaced_underscore(whole) || misplaced_underscore(fraction) {
            Err(invalid(UNDERSCORE_HINT.into()))
        } else if fraction.is_empty() {
            Err(invalid(format!("write `{literal}0`")))
        } else if DurationUnit::LARGEST_FIRST
            .iter()
            .any(|unit| suffix.starts_with(unit.as_str()))
        {
            Err(invalid(
                "a duration's numbers are whole, as in `1500ms` or `1s500ms`".into(),
            ))
        } else if !suffix.is_empty() {
            Err(invalid(
                "a float is digits, `.` and digits, as in `1.5`; there is no exponent".into(),
            ))
        } else {
            let text = literal.replace('_', "");
            let value = text
                .parse()
                .expect("digits, `.` and digits read as a double");
            Float::new(value)
                .map(TokenKind::Float)
                .ok_or_else(|| invalid("the float is too large".into()))
        };
        self.push_number(kind, start);
    }

    /// Pushes a number's token, or [`TokenKind::Invalid`] and the reason it is not one.
    fn push_number(&mut self, kind: Result<TokenKind, Diagnostic>, start: usize) {
        match kind {
            Ok(kind) => self.push(kind, start),
            Err(diag) => {
                self.diags.push(diag);
                self.push(TokenKind::Invalid, start);
            }
        }
    }

    /// A keyword or identifier. A word with a non-ASCII letter in it is one invalid
    /// identifier, not an error per character.
    fn word(&mut self, start: usize) {
        let len = self.src[start..self.end]
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(self.end - start);
        self.pos = start + len;
        let word = &self.src[start..self.pos];
        if !word.is_ascii() {
            self.diags.push(
                Diagnostic::error(
                    Span::new(start, self.pos),
                    format!("invalid identifier `{word}`"),
                )
                .hint("an identifier is ASCII letters, digits and `_`"),
            );
            self.push(TokenKind::Invalid, start);
            return;
        }
        let kind = match Keyword::from_word(word) {
            Some(kw) => TokenKind::Kw(kw),
            None => TokenKind::Ident(word.to_owned()),
        };
        self.push(kind, start);
    }

    /// Operators and brackets, longest match first.
    fn punct(&mut self, start: usize, b: u8) {
        let next = (start + 1 < self.end).then(|| self.bytes[start + 1]);
        let (kind, len) = match (b, next) {
            (b':', Some(b':')) => (TokenKind::ColonColon, 2),
            (b':', Some(b'=')) => (TokenKind::ColonEq, 2),
            (b':', _) => (TokenKind::Colon, 1),
            (b'+', Some(b'=')) => (TokenKind::OpEq(BinaryOp::Add), 2),
            (b'+', _) => (TokenKind::Plus, 1),
            (b'-', Some(b'>')) => (TokenKind::Arrow, 2),
            (b'-', Some(b'=')) => (TokenKind::OpEq(BinaryOp::Sub), 2),
            (b'-', _) => (TokenKind::Minus, 1),
            (b'<', Some(b'-')) => (TokenKind::LArrow, 2),
            (b'<', Some(b'=')) => (TokenKind::Le, 2),
            (b'<', _) => (TokenKind::Lt, 1),
            (b'>', Some(b'=')) => (TokenKind::Ge, 2),
            (b'>', _) => (TokenKind::Gt, 1),
            (b'?', Some(b'?')) if self.at("??=") => (TokenKind::OpEq(BinaryOp::Coalesce), 3),
            (b'?', Some(b'?')) => (TokenKind::QuestionQuestion, 2),
            (b'?', _) => (TokenKind::Question, 1),
            (b'!', Some(b'=')) => (TokenKind::BangEq, 2),
            (b'!', _) => (TokenKind::Bang, 1),
            (b'&', Some(b'&')) if self.at("&&=") => (TokenKind::OpEq(BinaryOp::And), 3),
            (b'&', Some(b'&')) => (TokenKind::AndAnd, 2),
            (b'|', Some(b'|')) if self.at("||=") => (TokenKind::OpEq(BinaryOp::Or), 3),
            (b'|', Some(b'|')) => (TokenKind::OrOr, 2),
            (b'|', Some(b'>')) => {
                // A line starting with `|>` continues the line before (§2.3); the comment
                // and blank lines between pushed no token.
                if self.line_start
                    && self
                        .tokens
                        .last()
                        .is_some_and(|t| t.kind == TokenKind::Newline)
                {
                    self.tokens.pop();
                }
                (TokenKind::PipeGt, 2)
            }
            (b'|', _) => (TokenKind::Pipe, 1),
            (b'=', Some(b'=')) => (TokenKind::EqEq, 2),
            (b'=', Some(b'>')) => (TokenKind::FatArrow, 2),
            (b'=', _) => (TokenKind::Eq, 1),
            (b'.', Some(b'.')) if self.at("..<") => (TokenKind::DotDotLt, 3),
            (b'.', Some(b'.')) => {
                self.pos = start + 2;
                self.diags.push(
                    Diagnostic::error(Span::new(start, self.pos), "`..` is not an operator")
                        .hint("a jitter range is `2m~3m`; `..<` is the loop range"),
                );
                self.push(TokenKind::Invalid, start);
                return;
            }
            (b'.', _) => (TokenKind::Dot, 1),
            (b'~', _) => (TokenKind::Tilde, 1),
            (b'*', Some(b'=')) => (TokenKind::OpEq(BinaryOp::Mul), 2),
            (b'*', _) => (TokenKind::Star, 1),
            (b'/', Some(b'=')) => (TokenKind::OpEq(BinaryOp::Div), 2),
            (b'/', _) => (TokenKind::Slash, 1),
            (b',', _) => (TokenKind::Comma, 1),
            (b';', _) => {
                self.mid_statement = true;
                (TokenKind::Semi, 1)
            }
            (b'(' | b'[' | b'{', _) => {
                self.brackets.push(b);
                self.mid_statement |= b == b'{';
                let kind = match b {
                    b'(' => TokenKind::LParen,
                    b'[' => TokenKind::LBracket,
                    _ => TokenKind::LBrace,
                };
                (kind, 1)
            }
            (b')', _) => {
                self.close(b'(');
                (TokenKind::RParen, 1)
            }
            (b']', _) => {
                self.close(b'[');
                (TokenKind::RBracket, 1)
            }
            (b'}', _) => {
                self.close(b'{');
                (TokenKind::RBrace, 1)
            }
            _ => {
                let c = self.src[start..]
                    .chars()
                    .next()
                    .expect("lexing starts on a character boundary");
                if c.is_alphabetic() {
                    return self.word(start);
                }
                self.pos = start + c.len_utf8();
                let span = Span::new(start, self.pos);
                let diag = match c {
                    '&' => Diagnostic::error(span, "unexpected `&`").hint("`&&` is logical and"),
                    '\'' => {
                        // A single-quoted string is one invalid token to its closing `'` on
                        // the line, so its text raises nothing more.
                        let line = &self.src[self.pos..self.line_end(self.pos)];
                        let text = match line.find('\'') {
                            Some(close) => {
                                self.pos += close + 1;
                                line[..close].replace('"', "\\\"")
                            }
                            None => "...".to_owned(),
                        };
                        Diagnostic::error(Span::new(start, self.pos), "unexpected character `'`")
                            .hint(format!("strings are written in double quotes: \"{text}\""))
                    }
                    c => Diagnostic::error(span, format!("unexpected character `{c}`"))
                        .hint("delete it"),
                };
                self.diags.push(diag);
                self.push(TokenKind::Invalid, start);
                return;
            }
        };
        self.pos = start + len;
        self.push(kind, start);
    }
}

/// The hint for a `_` that is not between two digits.
const UNDERSCORE_HINT: &str = "`_` goes between two digits, as in `1_000`";

/// Whether a run of digits and `_` has a `_` that is not between two digits.
fn misplaced_underscore(digits: &str) -> bool {
    digits.starts_with('_') || digits.ends_with('_') || digits.contains("__")
}

/// The hint for a duration whose milliseconds do not fit an `i64`, a duration's value.
const TOO_LARGE_HINT: &str = "the duration is too large";

/// Reads a duration whose first part's digits are well-formed and which has a unit, or
/// returns the hint for why it is not one.
fn duration(literal: &str) -> Result<TokenKind, String> {
    let parts = parts(literal)?;
    let in_order = parts
        .windows(2)
        .all(|pair| pair[0].1.millis() > pair[1].1.millis());
    if !in_order {
        let canonical = canonical(&parts).ok_or(TOO_LARGE_HINT)?;
        return Err(format!(
            "a duration's units go from largest to smallest, each once: write `{canonical}`"
        ));
    }
    let total = total_millis(&parts).ok_or(TOO_LARGE_HINT)?;
    let unit = parts.last().expect("a duration has a part").1;
    Ok(TokenKind::Duration {
        value: total / unit.millis(),
        unit,
    })
}

/// A duration literal's parts as written, digits and unit (`1h30m` is `1` `h`, `30`
/// `m`), or the hint for the first that is not a number and a unit.
fn parts(literal: &str) -> Result<Vec<(&str, DurationUnit)>, String> {
    let mut parts = Vec::new();
    let mut rest = literal;
    while !rest.is_empty() {
        let digits_len = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '_'))
            .unwrap_or(rest.len());
        let (digits, after) = rest.split_at(digits_len);
        let word_len = after
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(after.len());
        let (word, next) = after.split_at(word_len);
        if misplaced_underscore(digits) {
            return Err(UNDERSCORE_HINT.into());
        }
        if word.is_empty() {
            return Err("each part of a duration is a number and a unit, as in `1h30m`".into());
        }
        let unit = DurationUnit::from_word(word).ok_or_else(|| {
            format!("unknown unit `{word}`; a duration's units are `d`, `h`, `m`, `s` and `ms`")
        })?;
        parts.push((digits, unit));
        rest = next;
    }
    Ok(parts)
}

/// The milliseconds `parts` add up to, if they fit an `i64`, a duration's value.
fn total_millis(parts: &[(&str, DurationUnit)]) -> Option<u64> {
    parts
        .iter()
        .try_fold(0u64, |total, &(digits, unit)| {
            let value: u64 = digits.replace('_', "").parse().ok()?;
            total.checked_add(value.checked_mul(unit.millis())?)
        })
        .filter(|&total| i64::try_from(total).is_ok())
}

/// `parts` spelled the one way a duration may be: each unit written once, its numbers
/// summed, largest first (`30m1h` is `1h30m`, `1h2h` is `3h`). Nothing is carried into
/// a larger unit, since `90m` is a duration too. `None` if the total does not fit.
fn canonical(parts: &[(&str, DurationUnit)]) -> Option<String> {
    total_millis(parts)?;
    let mut text = String::new();
    for unit in DurationUnit::LARGEST_FIRST {
        let written: Vec<_> = parts.iter().filter(|&&(_, u)| u == unit).copied().collect();
        if !written.is_empty() {
            let value = total_millis(&written)? / unit.millis();
            let _ = write!(text, "{value}{}", unit.as_str());
        }
    }
    Some(text)
}

/// `text` as one duration literal and nothing else, in milliseconds: the one reader a
/// plugin manifest's default and a lowered settings scalar both go through.
pub(crate) fn duration_ms(text: &str) -> Option<i64> {
    let lexed = lex(text);
    match (lexed.diagnostics.is_empty(), lexed.tokens.as_slice()) {
        (true, [one, eof]) if eof.kind == TokenKind::Eof => match one.kind {
            TokenKind::Duration { value, unit } => Some(unit.literal_millis(value)),
            _ => None,
        },
        _ => None,
    }
}

/// Appends literal text, merging it into a preceding text segment.
fn push_text(out: &mut Vec<Segment>, text: &str) {
    if text.is_empty() {
        return;
    }
    match out.last_mut() {
        Some(Segment::Text(prev)) => prev.push_str(text),
        _ => out.push(Segment::Text(text.to_owned())),
    }
}

fn is_blank(text: &str) -> bool {
    text.trim_matches(BLANKS).is_empty()
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Whether `name` is an identifier, `[A-Za-z_][A-Za-z0-9_]*` (§2.4). A keyword is one
/// too; the lexer reads it as the keyword.
#[must_use]
pub fn is_identifier(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes
        .first()
        .is_some_and(|&b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.iter().all(|&b| is_word_byte(b))
}

/// Whether a `$` line written as `$ {text}` reads back as exactly `text` (§7.11), each `#{`
/// in it read as a `#{…}` and each `##{` as a literal `#{`: the formatter's rewrite of an
/// `sh` call and the hint that writes one as a `$` line both hold their text to it.
pub(crate) fn reads_back_as_a_dollar_line(text: &str) -> bool {
    !text.is_empty()
        // The lexer drops the blanks after `$`, and trailing ones would be invisible.
        && !text.starts_with(' ')
        && !text.ends_with(' ')
        // A trailing `\` continues a `$` line onto the next.
        && !text.ends_with('\\')
        // A `$` line ends at its line, and a `\r` or any other control character is
        // not written in one.
        && !text.contains(char::is_control)
}

/// The offset in `text` of the first run of exactly `n` backticks.
fn run_of(text: &str, n: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
        if len == n {
            return Some(i);
        }
        i += len.max(1);
    }
    None
}
