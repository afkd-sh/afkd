//!
//! It transcribes the grammar's rules in the grammar's precedence order:
//! - comments and a line-1 `#!` are the aside;
//! - strings and backtick strings, with their escapes, are strings, and a `##{` escape on
//!   a `$` line too;
//! - numbers, durations and `true`/`false`/`nil` are literals;
//! - a `#{…}` interpolation (a string inside it a string again) and the raw rest of a
//!   `$` line are deferred;
//! - the three marks where a value moves — `:=`, `<-` and the `$` that opens a command
//!   line — are the operator;
//! - keywords, `self`, `::`, `??`, `?`, `->`, `~` and the definition kinds `agent`,
//!   `sandbox`, `queue`, `service`, `daemon` are structure;
//! - identity is a name being declared (`name ::` at the start of a line), the kind
//!   argument of `service(…)`/`agent(…)`, the schema an instance fills in
//!   (`staging :: deploy.Target {`), the std package names `core`, `fs`, `git`,
//!   `env`, `daemon.`, `time.`, `strconv.` and `json.`, the prelude's `sh`, `len`, `delete_key`,
//!   `has_key`, `contains`, `int`, `float` and `sandbox(`, a plugin import's path, and
//!   every `UPPER_SNAKE` and `Ada_Case` word;
//! - everything else is plain: the theme's ink.
//!
//! Like the grammar, a word is painted by its spelling and the character after it, not by
//! what the parser would make of it, so a settings key spelled `service` paints as the
//! definition kind on both surfaces.

use crate::diag::Span;
use crate::lexer::{lex, Keyword, Segment, Token, TokenKind};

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
    /// A number, a duration, `true`/`false`/`nil`.
    Literal,
    /// Resolved at run time or handed on: an interpolation, a `$` line.
    Deferred,
    /// Where a value moves: a binding's `:=`, a send's `<-`, a command line's `$`.
    Operator,
    /// Painted in the theme's ink: blanks, punctuation, plain names.
    Plain,
}

impl Role {
    /// Every role.
    pub const ALL: [Role; 8] = [
        Role::Aside,
        Role::Structure,
        Role::Identity,
        Role::String,
        Role::Literal,
        Role::Deferred,
        Role::Operator,
        Role::Plain,
    ];

    /// The role's name: the theme's for the seven, `plain` for its ink.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Aside => "aside",
            Role::Structure => "structure",
            Role::Identity => "identity",
            Role::String => "string",
            Role::Literal => "literal",
            Role::Deferred => "deferred",
            Role::Operator => "operator",
            Role::Plain => "plain",
        }
    }
}

/// `src` cut into pieces, each with its role: in order, none empty, together covering
/// every byte of `src`. A piece is one token, comment or interpolation, or the run of text
/// between them; a token painted in two roles (a string around an interpolation, a `$`
/// line) is cut where the role changes.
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
        match &token.kind {
            TokenKind::Str(segments) | TokenKind::Fenced(segments) => {
                paint.span(token.span, Role::String);
                paint.interpolations(segments);
            }
            TokenKind::Shell(segments) => paint.shell(token.span, segments),
            TokenKind::Ident(name) => {
                let next = |kind: TokenKind| paint.next_on_line(tokens, index, &kind);
                paint.span(token.span, word_role(name, next));
            }
            kind => {
                if let Some(role) = token_role(kind) {
                    paint.span(token.span, role);
                }
            }
        }
    }
    // The grammar's patterns that read more than one token, which it tries before the
    // single words above wherever both could match.
    for (index, token) in tokens.iter().enumerate() {
        paint.plugin_import(tokens, index);
        paint.declaration(tokens, index);
        paint.instance_header(tokens, index);
        if let TokenKind::Ident(name) = &token.kind {
            if matches!(name.as_str(), "service" | "agent")
                && paint.next_on_line(tokens, index, &TokenKind::LParen)
            {
                paint.kind_argument(tokens, index);
            }
        }
    }
    paint.pieces()
}

/// The role of a token that is one word or mark, painted alone; `None` for plain.
fn token_role(kind: &TokenKind) -> Option<Role> {
    Some(match kind {
        TokenKind::Int(_) | TokenKind::Float(_) | TokenKind::Duration { .. } => Role::Literal,
        TokenKind::Kw(Keyword::True | Keyword::False | Keyword::Nil) => Role::Literal,
        TokenKind::Kw(_) => Role::Structure,
        TokenKind::ColonEq | TokenKind::LArrow => Role::Operator,
        TokenKind::ColonColon
        | TokenKind::QuestionQuestion
        | TokenKind::Question
        | TokenKind::Tilde
        | TokenKind::Arrow => Role::Structure,
        _ => return None,
    })
}

/// The role of word `name`, painted by its spelling and, for `daemon` and `sandbox`, by
/// whether `next` says a `.` or a `(` follows it on its line.
fn word_role(name: &str, next: impl Fn(TokenKind) -> bool) -> Role {
    match name {
        "core" | "fs" | "git" | "env" => Role::Identity,
        "daemon" | "time" | "strconv" | "json" if next(TokenKind::Dot) => Role::Identity,
        "sh" | "len" | "delete_key" | "has_key" | "contains" | "int" | "float" | "fail" => {
            Role::Identity
        }
        "sandbox" if next(TokenKind::LParen) => Role::Identity,
        "agent" | "sandbox" | "queue" | "service" | "daemon" => Role::Structure,
        name if is_constant_name(name) || is_type_name(name) => Role::Identity,
        _ => Role::Plain,
    }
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

/// `[A-Z][a-z0-9]+(_[A-Z][a-z0-9]*)*`: a type's case, the grammar's `type-name`.
fn is_type_name(word: &str) -> bool {
    let tail = |part: &str| {
        part.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    };
    let mut parts = word.split('_');
    let first = parts.next().unwrap_or_default();
    first.len() > 1
        && first.starts_with(|c: char| c.is_ascii_uppercase())
        && tail(&first[1..])
        && parts.all(|part| part.starts_with(|c: char| c.is_ascii_uppercase()) && tail(&part[1..]))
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
            let Segment::Interp(interp) = segment else {
                continue;
            };
            self.span(interp.span, Role::Deferred);
            for token in &interp.tokens {
                if let TokenKind::Str(inner) | TokenKind::Fenced(inner) = &token.kind {
                    self.span(token.span, Role::String);
                    self.interpolations(inner);
                }
            }
        }
    }

    /// Paints a `$` line spanning `span`: the `$` the operator, the rest deferred, a `##{`
    /// escape in it a string.
    fn shell(&mut self, span: Span, segments: &[Segment]) {
        let body = Span::new(span.start + 1, span.end.max(span.start + 1));
        self.span(Span::new(span.start, span.start + 1), Role::Operator);
        self.span(body, Role::Deferred);
        let text = &self.src[body.start..body.end];
        let escapes: Vec<usize> = text.match_indices("##{").map(|(at, _)| at).collect();
        for at in escapes {
            let start = body.start + at;
            self.span(Span::new(start, start + 3), Role::String);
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

    /// Whether `start..end` holds nothing but spaces and tabs.
    fn blank(&self, start: usize, end: usize) -> bool {
        self.src
            .get(start..end)
            .is_some_and(|gap| gap.bytes().all(|b| b == b' ' || b == b'\t'))
    }

    /// The grammar's `plugin-import`: `import "@scope/name"` paints its path as a name.
    fn plugin_import(&mut self, tokens: &[Token], index: usize) {
        let (Some(import), Some(path)) = (tokens.get(index), tokens.get(index + 1)) else {
            return;
        };
        if import.kind == TokenKind::Kw(Keyword::Import)
            && matches!(path.kind, TokenKind::Str(_))
            && self.src[path.span.start..].starts_with("\"@")
            && self.blank(import.span.end, path.span.start)
        {
            self.span(path.span, Role::Identity);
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
            word.starts_with(|c: char| match upper {
                true => c.is_ascii_uppercase(),
                false => c.is_ascii_lowercase() || c == '_',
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

    /// The grammar's `kind-argument`: `service(…)` and `agent(…)` paint the word as
    /// structure and every dotted name up to the first `)` as a name; nothing else in
    /// the parentheses is scoped.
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
