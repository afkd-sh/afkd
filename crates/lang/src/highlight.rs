//! Highlighting: every byte of a source in one of the seven [`Role`]s the site paints code
//! in, for the site's editor, which has no grammar engine. It transcribes the TextMate
//! grammar of `tools/vscode-afkd` in that grammar's precedence order, painting a word by
//! its spelling and the character after it, as the grammar does, so both surfaces agree. A
//! `$` line is read by a byte scanner that mirrors the grammar's own shell rules: command
//! words, flags, quotes, `$VAR`s, operators and a `# comment`, with every `#{…}` still afkd's.

use crate::diag::Span;
use crate::lexer::{lex, Interp, Keyword, Segment, Token, TokenKind};
use crate::parser::IMPORT_AS;

/// How the site paints a piece of source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// A comment, which recedes.
    Aside,
    /// What opens a block, and what binds.
    Structure,
    /// A name, and the classes it names.
    Identity,
    /// A string or a backtick string, and its escapes: text written as is.
    String,
    /// A number, a duration, `true`/`false`/`nil`, an enum value, a shell flag.
    Literal,
    /// Worked out when it is evaluated, at load in a constant, a setting or a default and in a
    /// run in code, or handed on: an interpolation, a `$` line's text and its `$VAR`s.
    Deferred,
    /// Where a value moves: a binding's `:=`, a command line's `$`.
    Operator,
    /// Painted in the theme's ink: blanks, punctuation, plain names.
    Plain,
}

impl Role {
    /// Every role.
    pub const ALL: [Self; 8] = [
        Self::Aside,
        Self::Structure,
        Self::Identity,
        Self::String,
        Self::Literal,
        Self::Deferred,
        Self::Operator,
        Self::Plain,
    ];

    /// The role's name: the theme's for the seven, `plain` for its ink.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aside => "aside",
            Self::Structure => "structure",
            Self::Identity => "identity",
            Self::String => "string",
            Self::Literal => "literal",
            Self::Deferred => "deferred",
            Self::Operator => "operator",
            Self::Plain => "plain",
        }
    }
}

/// `src` cut into pieces, each with its role: in order, none empty, together covering
/// every byte of `src`. A piece is one token, comment or interpolation, or the run of text
/// between them; a token painted in two roles (a string around an interpolation, a `$`
/// line) is cut where the role changes.
#[must_use]
pub fn highlight(src: &str) -> Vec<(Span, Role)> {
    let lexed = lex(src);
    let mut paint = Painter::new(src);
    if src.starts_with("#!") {
        paint.span(
            Span::new(0, src.find('\n').unwrap_or(src.len())),
            Role::Aside,
        );
    }
    for comment in &lexed.comments {
        paint.span(*comment, Role::Aside);
    }
    let tokens = &lexed.tokens;
    for (index, token) in tokens.iter().enumerate() {
        match paint_of(&token.kind) {
            Paint::Role(role) => paint.span(token.span, role),
            Paint::Text(segments) => {
                paint.span(token.span, Role::String);
                paint.interpolations(segments);
            }
            Paint::Shell(segments) => {
                // After its options, the `$` is theirs.
                let own_dollar = !index
                    .checked_sub(1)
                    .is_some_and(|i| matches!(tokens[i].kind, TokenKind::ShellOptions(_)));
                paint.shell(token.span, segments, own_dollar);
            }
            Paint::Options(options) => paint.options(options),
            Paint::Word(name) => {
                let after_dot = paint.src[..token.span.start].ends_with('.');
                let next = |kind: TokenKind| paint.next_on_line(tokens, index, &kind);
                let touching = |kind: TokenKind| Painter::touching_next(tokens, index, &kind);
                let rest = &paint.src[token.span.end..];
                paint.span(token.span, word_role(name, after_dot, rest, next, touching));
            }
            Paint::Ink => {}
        }
    }
    // An enum value's match starts at its `.`, before the word's, so the grammar paints it
    // over the word; the patterns below start earlier still and paint over it in turn.
    for index in 0..tokens.len() {
        paint.enum_value(tokens, index);
    }
    // The grammar's patterns that read more than one token, which it tries before the
    // single words above wherever both could match.
    for (index, token) in tokens.iter().enumerate() {
        paint.import(tokens, index);
        paint.declaration(tokens, index);
        paint.instance_header(tokens, index);
        paint.jailed_name(tokens, index);
        if let TokenKind::Ident(name) = &token.kind {
            // `agent(…)` heads an agent's block; after a `.`, `claude.agent(…)` is a call.
            let after_dot = paint.src[..token.span.start].ends_with('.');
            let kind = name == "service" || (name == "agent" && !after_dot);
            if kind && paint.next_on_line(tokens, index, &TokenKind::LParen) {
                paint.kind_argument(tokens, index);
            }
        }
    }
    paint.pieces()
}

/// How one token is painted on its own, before the patterns that read its neighbours.
enum Paint<'a> {
    /// In one role throughout.
    Role(Role),
    /// A string, around its interpolations.
    Text(&'a [Segment]),
    /// A `$` line.
    Shell(&'a [Segment]),
    /// A `$` line's `$(…)`.
    Options(&'a Interp),
    /// A word, painted by its spelling and what stands beside it.
    Word(&'a str),
    /// In the ink.
    Ink,
}

/// How `kind` is painted. Every token kind the lexer has is named here and none falls to a
/// catch-all, so a kind added to the lexer does not compile until its colour is decided, and
/// the site's parity test then holds that decision to the grammar.
#[deny(clippy::wildcard_enum_match_arm)]
fn paint_of(kind: &TokenKind) -> Paint<'_> {
    match kind {
        TokenKind::Ident(name) => Paint::Word(name),
        TokenKind::Str(segments) | TokenKind::Fenced(segments) => Paint::Text(segments),
        TokenKind::Shell(segments) => Paint::Shell(segments),
        TokenKind::ShellOptions(options) => Paint::Options(options),
        TokenKind::Int(_) | TokenKind::Float(_) | TokenKind::Duration { .. } => {
            Paint::Role(Role::Literal)
        }
        TokenKind::Kw(Keyword::True | Keyword::False | Keyword::Nil) => Paint::Role(Role::Literal),
        TokenKind::Kw(
            Keyword::Package
            | Keyword::Import
            | Keyword::Proc
            | Keyword::If
            | Keyword::Else
            | Keyword::For
            | Keyword::In
            | Keyword::Return
            | Keyword::Break
            | Keyword::Continue
            | Keyword::With
            | Keyword::Jailed
            | Keyword::Parallel
            | Keyword::Struct
            | Keyword::Enum
            | Keyword::Schema
            | Keyword::SelfKw
            | Keyword::Mut,
        )
        | TokenKind::ColonColon
        | TokenKind::QuestionQuestion
        | TokenKind::Question
        | TokenKind::Tilde
        | TokenKind::Arrow
        | TokenKind::FatArrow
        | TokenKind::DotDotLt => Paint::Role(Role::Structure),
        TokenKind::ColonEq => Paint::Role(Role::Operator),
        // The plain operators and the punctuation are the ink by design; a `.` that opens
        // an enum value is painted over by the enum pass.
        TokenKind::OpEq(_)
        | TokenKind::Bang
        | TokenKind::AndAnd
        | TokenKind::OrOr
        | TokenKind::LParen
        | TokenKind::RParen
        | TokenKind::LBracket
        | TokenKind::RBracket
        | TokenKind::LBrace
        | TokenKind::RBrace
        | TokenKind::Comma
        | TokenKind::Semi
        | TokenKind::Colon
        | TokenKind::Dot
        | TokenKind::Eq
        | TokenKind::EqEq
        | TokenKind::BangEq
        | TokenKind::Lt
        | TokenKind::Le
        | TokenKind::Gt
        | TokenKind::Ge
        | TokenKind::Plus
        | TokenKind::Minus
        | TokenKind::Star
        | TokenKind::Slash
        | TokenKind::Pipe
        | TokenKind::PipeGt
        | TokenKind::LArrow
        | TokenKind::Newline
        | TokenKind::Invalid
        | TokenKind::Eof => Paint::Ink,
    }
}

/// The role of word `name`, painted by its spelling and by what stands beside it: whether
/// a `.` is the byte before it (`after_dot`), the source after it (`rest`), whether `next`
/// says a `.`, `(` or `[` follows it on its line, and whether `touching` says one follows
/// it with nothing between.
fn word_role(
    name: &str,
    after_dot: bool,
    rest: &str,
    next: impl Fn(TokenKind) -> bool,
    touching: impl Fn(TokenKind) -> bool,
) -> Role {
    match name {
        "match" if !after_dot && starts_match(rest) => Role::Structure,
        // A test block's word, where a string follows it (§3.8): `x.test`, a map's `test:` and
        // a call's `test=` are names.
        "test" if !after_dot && starts_test(rest) => Role::Structure,
        // A type, or before a `(` the prelude's conversion, and before a `.` its package;
        // after a `.`, a package's own.
        "int" | "float" if after_dot && !next(TokenKind::LParen) => Role::Plain,
        "bool" | "str" | "duration" if !after_dot => Role::Identity,
        // A global type before its brackets; an indexed local named `list` paints so too, as
        // nothing in its position tells it apart.
        "list" | "map" | "result" if !after_dot && touching(TokenKind::LBracket) => Role::Identity,
        "fs" | "git" | "env" | "int" | "float" | "sh" | "exec" | "len" | "delete_key"
        | "has_key" | "contains" | "sort" | "reverse" | "slice" | "unique" | "keys" | "values"
        | "fail" | "inspect" => Role::Identity,
        "queue" | "unqueue" if next(TokenKind::LParen) => Role::Identity,
        "jail" | "queue" | "service" | "daemon" => Role::Structure,
        // A member after a `.` is a package's own: `claude.agent(…)`.
        "agent" if !after_dot => Role::Structure,
        // A package before a `.`, painted by its position alone, alike for every package; a
        // local there paints the same, as nothing in its position tells it apart.
        name if !after_dot
            && next(TokenKind::Dot)
            && name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_') =>
        {
            Role::Identity
        }
        name if is_constant_name(name) || is_type_name(name) => Role::Identity,
        _ => Role::Plain,
    }
}

/// Whether a `match` followed by `rest` starts a match statement, as the grammar's
/// `keyword-control` reads it: blanks, then a character that can start the value matched.
/// A string, an operator, a `,`, a `.` or the line's end after it leave the word a name,
/// as fswatch's `match "**/*.rs"` setting and `match := 1` are.
fn starts_match(rest: &str) -> bool {
    let value = rest.trim_start_matches([' ', '\t']);
    value.len() < rest.len()
        && value.bytes().next().is_some_and(|b| {
            !matches!(
                b,
                b'\r' | b'\n' | b'"' | b'`' | b'=' | b':' | b',' | b'.' | b';' | b'+' | b'-' | b'/'
            )
        })
}

/// Whether a `test` followed by `rest` starts a test block, as the grammar's
/// `keyword-control` reads it: blanks, if any, then the `"` that opens its name.
fn starts_test(rest: &str) -> bool {
    rest.trim_start_matches([' ', '\t']).starts_with('"')
}

/// `[A-Z][A-Z0-9]*(_[A-Z0-9]+)*`: a constant's case, the grammar's `constant-name`.
fn is_constant_name(word: &str) -> bool {
    let mut parts = word.split('_');
    let first = parts.next().unwrap_or_default();
    let upper = |part: &str| {
        part.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    };
    first.starts_with(|c: char| c.is_ascii_uppercase())
        && upper(first)
        && parts.all(|part| !part.is_empty() && upper(part))
}

/// `[A-Z][a-z0-9]+(_?[A-Z][a-z0-9]*)*`: a type's case, `Ada_Case` or `PascalCase`, the
/// grammar's `type-name`. Every part between `_`s starts with a capital and holds only ASCII
/// letters and digits, and the word's first capital is followed by a small letter or digit.
fn is_type_name(word: &str) -> bool {
    let humps = |part: &str| {
        part.starts_with(|c: char| c.is_ascii_uppercase())
            && part.bytes().all(|b| b.is_ascii_alphanumeric())
    };
    let mut parts = word.split('_');
    let first = parts.next().unwrap_or_default();
    humps(first)
        && first
            .as_bytes()
            .get(1)
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && parts.all(humps)
}

/// Whether a byte cannot stand in the grammar's `CMD`, a command word: a blank, a shell
/// operator, a bracket, a quote, `#`, `$` or `\`. A command word does not start with `-`
/// either.
fn ends_command(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t'
            | b'\r'
            | b'\n'
            | b'|'
            | b'&'
            | b';'
            | b'<'
            | b'>'
            | b'('
            | b')'
            | b'{'
            | b'}'
            | b'"'
            | b'\''
            | b'`'
            | b'#'
            | b'$'
            | b'\\'
    )
}

/// Reads a `$` line's text as the grammar's `shell-line` patterns do, trying them in their
/// order at each byte, and collects what it paints, outer before inner. Every paint starts
/// and ends on an ASCII byte or the text's end, so each falls on character boundaries.
///
/// The grammar's approximations hold here too: a command word is the word right after the
/// `$` or after `|`, `||`, `&&` or `;` on the same line, so a continuation line's first word
/// is an argument; a quote ends at its line's end; `2>&1` paints its digits as arguments.
struct Shell<'a> {
    bytes: &'a [u8],
    /// Where the line's text ends.
    end: usize,
    /// Each `#{…}` of the line, which is afkd's in every shell context and so jumped whole.
    interps: &'a [Span],
    paints: Vec<(Span, Role)>,
}

impl Shell<'_> {
    /// The paints of the text from `start`, right after the `$`.
    fn scan(mut self, start: usize) -> Vec<(Span, Role)> {
        let mut at = start;
        while self.byte(at).is_some_and(|b| b == b' ' || b == b'\t') {
            at += 1;
        }
        if at > start {
            at = self.command(at);
        }
        while at < self.end {
            at = self.step(at);
        }
        self.paints
    }

    /// The byte at `at`, if it is in the line's text.
    fn byte(&self, at: usize) -> Option<u8> {
        (at < self.end).then(|| self.bytes[at])
    }

    fn paint(&mut self, start: usize, end: usize, role: Role) {
        self.paints.push((Span::new(start, end), role));
    }

    /// Whether the byte before `at` is a blank or a line's end: `(?<![^ \t])`.
    fn word_start(&self, at: usize) -> bool {
        matches!(self.bytes[..at].last(), Some(b' ' | b'\t' | b'\n'))
    }

    /// Where the line `at` is on ends.
    fn line_end(&self, at: usize) -> usize {
        self.bytes[at..self.end]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(self.end, |offset| at + offset)
    }

    /// What every shell context tries first, a `##{` escape and then a `#{…}`: where the
    /// one at `at` ends, if one starts there.
    fn afkd_at(&mut self, at: usize) -> Option<usize> {
        if self.bytes[at..self.end].starts_with(b"##{") {
            self.paint(at, at + 3, Role::String);
            return Some(at + 3);
        }
        self.interps
            .iter()
            .find(|interp| interp.start == at)
            .map(|interp| interp.end)
    }

    /// Reads the pattern that starts at `at`, or one byte when none does; where it ends.
    fn step(&mut self, at: usize) -> usize {
        if let Some(end) = self.afkd_at(at) {
            return end;
        }
        let next = self.byte(at + 1);
        match self.bytes[at] {
            b'\\' if next.is_some_and(|b| !matches!(b, b'#' | b' ' | b'\t' | b'\r' | b'\n')) => {
                at + 2
            }
            b'#' if self.word_start(at) && next != Some(b'{') => {
                let end = self.line_end(at);
                self.enclosed(at, end, Role::Aside, None, false)
            }
            b'"' => {
                let end = self.line_end(at);
                self.enclosed(at, end, Role::String, Some(b'"'), true)
            }
            b'\'' => {
                let end = self.line_end(at);
                self.enclosed(at, end, Role::String, Some(b'\''), false)
            }
            b'$' => self.variable(at).unwrap_or(at + 1),
            b'&' if next == Some(b'&') => self.list_operator(at, 2),
            b'|' if next == Some(b'|') => self.list_operator(at, 2),
            b'|' | b';' => self.list_operator(at, 1),
            b'>' if next == Some(b'>') => {
                self.paint(at, at + 2, Role::Structure);
                at + 2
            }
            b'>' | b'<' | b'&' => {
                self.paint(at, at + 1, Role::Structure);
                at + 1
            }
            b'-' if self.word_start(at) => self.option(at).unwrap_or(at + 1),
            _ => at + 1,
        }
    }

    /// Paints in `role` what opens at `at` with one byte (a `#`, a quote) or two (`${`),
    /// through its `close` or up to `end`, its line's end. Inside it reads only `##{` and
    /// `#{…}`, and with `quoting`, a double quote's `\"`-style escapes and its variables.
    /// Where it ends.
    fn enclosed(
        &mut self,
        at: usize,
        end: usize,
        role: Role,
        close: Option<u8>,
        quoting: bool,
    ) -> usize {
        let outer = self.paints.len();
        let mut inside = if self.bytes[at] == b'$' {
            at + 2
        } else {
            at + 1
        };
        let stop = loop {
            if inside >= end {
                break end;
            }
            if close == Some(self.bytes[inside]) {
                break inside + 1;
            }
            inside = match self.afkd_at(inside) {
                Some(after) => after,
                None if quoting
                    && self.bytes[inside] == b'\\'
                    && matches!(self.byte(inside + 1), Some(b'"' | b'$' | b'`' | b'\\')) =>
                {
                    inside + 2
                }
                None if quoting && self.bytes[inside] == b'$' => {
                    self.variable(inside).unwrap_or(inside + 1)
                }
                None => inside + 1,
            };
        };
        // Under what was painted inside it.
        self.paints.insert(outer, (Span::new(at, stop), role));
        stop
    }

    /// Paints the variable whose `$` is at `at`, `${…}`, `$NAME` or a special parameter
    /// such as `$?`, if one is there; where it ends. `$#{` is a `$` before an interpolation.
    fn variable(&mut self, at: usize) -> Option<usize> {
        let next = self.byte(at + 1)?;
        let end = if next == b'{' {
            let end = self.line_end(at);
            return Some(self.enclosed(at, end, Role::Deferred, Some(b'}'), false));
        } else if next.is_ascii_alphabetic() || next == b'_' {
            let mut end = at + 2;
            while self
                .byte(end)
                .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                end += 1;
            }
            end
        } else if next.is_ascii_digit()
            || b"@?$!*-".contains(&next)
            || (next == b'#' && self.byte(at + 2) != Some(b'{'))
        {
            at + 2
        } else {
            return None;
        };
        self.paint(at, end, Role::Deferred);
        Some(end)
    }

    /// Paints the command word that starts at `at`, if one does; where it ends.
    fn command(&mut self, at: usize) -> usize {
        match self.byte(at) {
            Some(b) if b != b'-' && !ends_command(b) => {
                let mut end = at + 1;
                while self.byte(end).is_some_and(|b| !ends_command(b)) {
                    end += 1;
                }
                self.paint(at, end, Role::Identity);
                end
            }
            _ => at,
        }
    }

    /// Paints the list operator `len` bytes long at `at`, and the command word after it on
    /// its line; where they end.
    fn list_operator(&mut self, at: usize, len: usize) -> usize {
        self.paint(at, at + len, Role::Structure);
        let mut word = at + len;
        while self.byte(word).is_some_and(|b| b == b' ' || b == b'\t') {
            word += 1;
        }
        match self.command(word) {
            end if end > word => end,
            _ => at + len,
        }
    }

    /// Paints the flag at `at`, `--?[A-Za-z0-9][A-Za-z0-9_-]*=?`, if one is there; where it
    /// ends.
    fn option(&mut self, at: usize) -> Option<usize> {
        let alnum = |b: Option<u8>| b.is_some_and(|b| b.is_ascii_alphanumeric());
        let name = if self.byte(at + 1) == Some(b'-') && alnum(self.byte(at + 2)) {
            at + 2
        } else if alnum(self.byte(at + 1)) {
            at + 1
        } else {
            return None;
        };
        let mut end = name + 1;
        while self
            .byte(end)
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            end += 1;
        }
        if self.byte(end) == Some(b'=') {
            end += 1;
        }
        self.paint(at, end, Role::Literal);
        Some(end)
    }
}

/// A role per byte, and where a piece must end even when the role does not change.
struct Painter<'a> {
    src: &'a str,
    roles: Vec<Role>,
    cuts: Vec<bool>,
}

impl<'a> Painter<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            roles: vec![Role::Plain; src.len()],
            cuts: vec![false; src.len() + 1],
        }
    }

    /// Paints `span` in `role`, over whatever it was.
    fn span(&mut self, span: Span, role: Role) {
        let (start, end) = (span.start.min(self.src.len()), span.end.min(self.src.len()));
        self.roles[start..end].fill(role);
        self.cuts[start] = true;
        self.cuts[end] = true;
    }

    /// Paints each `#{…}` of `segments` deferred, and each string inside one a string.
    fn interpolations(&mut self, segments: &[Segment]) {
        for segment in segments {
            if let Segment::Interp(interp) = segment {
                self.deferred(interp.span, interp);
            }
        }
    }

    /// Paints `span` deferred, and each string among `nested`'s tokens a string.
    fn deferred(&mut self, span: Span, nested: &Interp) {
        self.span(span, Role::Deferred);
        for token in &nested.tokens {
            if let TokenKind::Str(inner) | TokenKind::Fenced(inner) = &token.kind {
                self.span(token.span, Role::String);
                self.interpolations(inner);
            }
        }
    }

    /// Paints a `$` line's `$(…)`: the `$` the operator, and its options, worked out when the
    /// line runs, deferred as a `#{…}` is.
    fn options(&mut self, options: &Interp) {
        let span = options.span;
        self.span(Span::new(span.start, span.start + 1), Role::Operator);
        self.deferred(Span::new(span.start + 1, span.end), options);
    }

    /// Paints a `$` line's command spanning `span`: its `$` the operator when it is its own
    /// (`own_dollar`, not one that options took), the rest deferred, over that the shell in it
    /// as the grammar's `shell-*` rules read it, and last each `#{…}`.
    fn shell(&mut self, span: Span, segments: &[Segment], own_dollar: bool) {
        let body = if own_dollar {
            self.span(Span::new(span.start, span.start + 1), Role::Operator);
            Span::new(span.start + 1, span.end.max(span.start + 1))
        } else {
            span
        };
        self.span(body, Role::Deferred);
        let interps: Vec<Span> = segments
            .iter()
            .filter_map(|segment| match segment {
                Segment::Interp(interp) => Some(interp.span),
                Segment::Text(_) => None,
            })
            .collect();
        let shell = Shell {
            bytes: self.src.as_bytes(),
            end: body.end,
            interps: &interps,
            paints: Vec::new(),
        };
        for (span, role) in shell.scan(body.start) {
            self.span(span, role);
        }
        self.interpolations(segments);
    }

    /// Whether the token after `tokens[index]` is `kind`, with nothing but spaces and tabs
    /// between: the grammar's `(?=\s*.)` lookahead, which does not cross a line.
    fn next_on_line(&self, tokens: &[Token], index: usize, kind: &TokenKind) -> bool {
        let (Some(token), Some(next)) = (tokens.get(index), tokens.get(index + 1)) else {
            return false;
        };
        next.kind == *kind && self.blank(token.span.end, next.span.start)
    }

    /// Whether the token after `tokens[index]` is `kind` and starts where it ends: the
    /// grammar's `(?=\[)` lookahead.
    fn touching_next(tokens: &[Token], index: usize, kind: &TokenKind) -> bool {
        let (Some(token), Some(next)) = (tokens.get(index), tokens.get(index + 1)) else {
            return false;
        };
        next.kind == *kind && token.span.end == next.span.start
    }

    /// Whether `start..end` holds nothing but spaces and tabs.
    fn blank(&self, start: usize, end: usize) -> bool {
        self.src
            .get(start..end)
            .is_some_and(|gap| gap.bytes().all(|b| b == b' ' || b == b'\t'))
    }

    /// Whether `start..end` holds at least one space or tab and nothing else: `\s+`.
    fn spaced(&self, start: usize, end: usize) -> bool {
        start < end && self.blank(start, end)
    }

    /// The grammar's `enum-value`: a `.` touching the name after it, where the byte before
    /// the `.` is not a word's, a closing bracket's, a quote's or another `.`, paints the
    /// two as one literal.
    fn enum_value(&mut self, tokens: &[Token], index: usize) {
        let (Some(dot), Some(name)) = (tokens.get(index), tokens.get(index + 1)) else {
            return;
        };
        let operand = self.src.as_bytes()[..dot.span.start]
            .last()
            .is_none_or(|b| !(b.is_ascii_alphanumeric() || b"_)]}\".".contains(b)));
        if dot.kind == TokenKind::Dot
            && matches!(name.kind, TokenKind::Ident(_) | TokenKind::Kw(_))
            && dot.span.end == name.span.start
            && operand
        {
            self.span(Span::new(dot.span.start, name.span.end), Role::Literal);
        }
    }

    /// The grammar's `import`: `import "@scope/name"` paints its path as a name, and an
    /// `as` after a path, the plugin's or a closed one with no `\` in it, as the keyword.
    fn import(&mut self, tokens: &[Token], index: usize) {
        let (Some(import), Some(path)) = (tokens.get(index), tokens.get(index + 1)) else {
            return;
        };
        if import.kind != TokenKind::Kw(Keyword::Import)
            || !matches!(path.kind, TokenKind::Str(_))
            || !self.spaced(import.span.end, path.span.start)
        {
            return;
        }
        let text = &self.src[path.span.start..path.span.end];
        let plugin = text.starts_with("\"@");
        if plugin {
            self.span(path.span, Role::Identity);
        }
        // The path as the rule reads it: `"[^"]*"` for a plugin's, `"[^"\\]*"` for any other.
        let closed = text
            .strip_prefix('"')
            .and_then(|text| text.strip_suffix('"'))
            .is_some_and(|inner| !inner.contains('"') && (plugin || !inner.contains('\\')));
        let Some(alias) = tokens.get(index + 2) else {
            return;
        };
        if closed
            && matches!(&alias.kind, TokenKind::Ident(word) if word == IMPORT_AS)
            && self.spaced(path.span.end, alias.span.start)
        {
            self.span(alias.span, Role::Structure);
        }
    }

    /// The grammar's `declaration`: a word first on its line and then `::` paints the word
    /// as a name.
    fn declaration(&mut self, tokens: &[Token], index: usize) {
        let name = &tokens[index];
        if !matches!(name.kind, TokenKind::Ident(_) | TokenKind::Kw(_)) {
            return;
        }
        let line_start = self.src[..name.span.start]
            .rfind('\n')
            .map_or(0, |at| at + 1);
        if !self.blank(line_start, name.span.start) {
            return;
        }
        if self.next_on_line(tokens, index, &TokenKind::ColonColon) {
            self.span(name.span, Role::Identity);
        }
    }

    /// The grammar's `instance-header`: a `lower_snake` word first on its line, `::`, then
    /// a name whose last segment starts upper-case, `Target` or `deploy.Target`, and a `{`
    /// on the line, paints the schema's whole name as a name, as a definition's kind is.
    fn instance_header(&mut self, tokens: &[Token], index: usize) {
        let first = |word: &str, upper: bool| {
            word.starts_with(|c: char| {
                if upper {
                    c.is_ascii_uppercase()
                } else {
                    c.is_ascii_lowercase() || c == '_'
                }
            })
        };
        let word = |at: usize| match tokens.get(at).map(|t| &t.kind) {
            Some(TokenKind::Ident(word)) => Some(word.as_str()),
            _ => None,
        };
        let Some(name) = word(index) else {
            return;
        };
        let line_start = self.src[..tokens[index].span.start]
            .rfind('\n')
            .map_or(0, |at| at + 1);
        if !first(name, false)
            || !self.blank(line_start, tokens[index].span.start)
            || !self.next_on_line(tokens, index, &TokenKind::ColonColon)
            || !self.blank(
                tokens[index + 1].span.end,
                tokens[(index + 2).min(tokens.len() - 1)].span.start,
            )
        {
            return;
        }
        // `pkg.` touching the schema's name, then the name itself.
        let start = index + 2;
        let touching = |at: usize| tokens[at].span.end == tokens[at + 1].span.start;
        let last = match (
            word(start),
            tokens.get(start + 1).map(|t| &t.kind),
            word(start + 2),
        ) {
            (Some(pkg), Some(TokenKind::Dot), Some(_))
                if first(pkg, false) && touching(start) && touching(start + 1) =>
            {
                start + 2
            }
            _ => start,
        };
        match word(last) {
            Some(schema) if first(schema, true) => {}
            _ => return,
        }
        if self.next_on_line(tokens, last, &TokenKind::LBrace) {
            let span = Span::new(tokens[start].span.start, tokens[last].span.end);
            self.span(span, Role::Identity);
        }
    }

    /// The grammar's `jailed-name`: the name after `jailed`, `build_jail` or `ci.build_jail`,
    /// paints as a name.
    fn jailed_name(&mut self, tokens: &[Token], index: usize) {
        let (Some(keyword), Some(first)) = (tokens.get(index), tokens.get(index + 1)) else {
            return;
        };
        if keyword.kind != TokenKind::Kw(Keyword::Jailed)
            || !matches!(first.kind, TokenKind::Ident(_))
            || !self.spaced(keyword.span.end, first.span.start)
        {
            return;
        }
        let mut end = first.span.end;
        if let (Some(dot), Some(member)) = (tokens.get(index + 2), tokens.get(index + 3)) {
            if dot.kind == TokenKind::Dot
                && matches!(member.kind, TokenKind::Ident(_))
                && dot.span.start == first.span.end
                && dot.span.end == member.span.start
            {
                end = member.span.end;
            }
        }
        self.span(Span::new(first.span.start, end), Role::Identity);
    }

    /// The grammar's `kind-argument`: `service(…)` and `agent(…)` paint the word as structure
    /// and every dotted name up to the first `)` as a name; nothing else in the parentheses is
    /// scoped.
    fn kind_argument(&mut self, tokens: &[Token], index: usize) {
        self.span(tokens[index].span, Role::Structure);
        let open = tokens[index + 1].span.end;
        let close = tokens[index + 1..]
            .iter()
            .find(|t| matches!(t.kind, TokenKind::RParen | TokenKind::Eof))
            .map_or(self.src.len(), |t| t.span.start);
        self.span(Span::new(open, close), Role::Plain);
        let starts = |b: u8| b.is_ascii_alphabetic() || b == b'_';
        let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let bytes = &self.src.as_bytes()[open..close];
        let mut at = 0;
        while at < bytes.len() {
            if !starts(bytes[at]) {
                at += 1;
                continue;
            }
            let start = at;
            loop {
                while at < bytes.len() && word(bytes[at]) {
                    at += 1;
                }
                match bytes.get(at..at + 2) {
                    Some([b'.', next]) if starts(*next) => at += 1,
                    _ => break,
                }
            }
            self.span(Span::new(open + start, open + at), Role::Identity);
        }
    }

    /// The pieces: a new one wherever the role changes or a painted span starts or ends.
    fn pieces(&self) -> Vec<(Span, Role)> {
        let mut pieces: Vec<(Span, Role)> = Vec::new();
        for (at, &role) in self.roles.iter().enumerate() {
            match pieces.last_mut() {
                Some((span, last)) if *last == role && !self.cuts[at] => span.end = at + 1,
                _ => pieces.push((Span::new(at, at + 1), role)),
            }
        }
        pieces
    }
}
