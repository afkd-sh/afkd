//! The v2 parser (lang-v2 §3-§8, grammar sketch §21.1).
//!
//! [`parse`] lexes one file and parses its tokens into a [`File`], reporting every
//! syntax error in the file rather than stopping at the first (§18.1). On an error it
//! skips to the next terminator or closing brace and carries on, and the nodes around
//! the error are still built, with [`ExprKind::Error`] where a value could not be read.
//!
//! Decisions the spec leaves to the parser:
//! - **Separators (§2.3, §2.6).** Two statements, settings or declarations on one line
//!   need a `;` between them, and items of a list, map, argument list or parameter
//!   list need a `,`. A bracketed list spans lines when a line break sits between two
//!   of its own pieces (the brackets, the items and the commas), not inside an item;
//!   the line break a backtick string's closing fence must end its line with is the
//!   string's own too, so `sh(` a backtick string `)` needs no trailing comma. A list
//!   that spans lines ends every item with `,`, and a list on one line ends without
//!   one. Empty lists are exempt. A setting's value may be a bare comma list, `a, b`,
//!   read as the list `[ a, b ]` (§4.3), where a line ending in `,` carries the list onto
//!   the next; code, constants and literals keep their brackets.
//! - **Settings bodies (§4.3)** are read without the schema. After `key {`, a map
//!   entry (`IDENT :` or `STRING :`, but not a typed local) makes the braces a map
//!   literal, and `IDENT` then a value on the same line (a name, literal, `{`, `-` or
//!   `!`) makes them a nested body. `IDENT [` looks past the matching `]`: a `(`, `.`,
//!   `[`, `<-` or assignment there makes a statement through an index (`build[repo]()`),
//!   anything else a nested body whose first value is a list (`quit [ "ctrl-q" ]`).
//!   Everything else, empty braces included, is a code block. The checker matches the
//!   result against the key's schema.
//! - **Code slots (§12.6)** are `key(params) { … }`: a key followed by `(` is a slot
//!   when the parentheses cannot hold an expression (`()`, a name then `,`, `:` or `{`)
//!   or when a `{` follows them, so `key (expr)` still reads as a value. A slot without
//!   parentheses reads as a code block, which the checker reports with the kind's
//!   parameters.
//! - **Struct literals (§5.8).** After a name or a dotted name, a `{` on the same line
//!   starts a literal when the first thing inside it is `IDENT :` that is not a typed
//!   local, or when it is `}` and the `{` touches the name (`Repo{}`, so an empty
//!   literal reports its missing fields). Anything else keeps its meaning, so `if ok {`,
//!   `for r in repos {` and `if r == Repo{ path: p } {` need no parentheses.
//! - **Schemas and instances (§5.11).** `Name :: schema { … }` declares a schema, its
//!   fields read as a struct's are, each with an optional `= default`, and a field
//!   whose whole type is `proc(params) -> T` a code slot, never optional, so
//!   `(proc() -> T)?` there is reported as `proc()?` is. After `name ::`, a
//!   name or dotted name and a `{` on its line that does not open a struct literal by
//!   the rule above declare an instance, `staging :: Target { host "x" }`, its braces a
//!   settings body: so `Target{ host: "x" }` stays a literal, for the checker to report,
//!   and `Target { }`, spaced, is an empty instance.
//! - **Typed locals (§7.2).** `name: T = value` declares a local of type `T`. Inside
//!   braces, an `IDENT :` whose line reaches an `=` outside any brackets, before a `,`,
//!   `;` or `}`, is one, so the braces are a block: no map entry or struct field holds a
//!   bare `=`. `name: T` with no value is an error, and only a plain name takes a type.
//! - **Enums (§5.2).** `Name :: enum { a, b }` declares one, its members read as a
//!   struct's fields are, and an empty one is reported. A `.` where an operand starts,
//!   followed by a name touching it, is an enum value whose type its context gives:
//!   `.staging`.
//! - **Type names.** A bare word in a type position other than a primitive, `list` and
//!   `map` is a named type (a struct or an enum) for the resolver to judge; only the
//!   lowercase spellings of built-in types (`agent`, `sandbox`, …) are reported here,
//!   with their `core.` spelling, or their kind's for an agent or a reply. A set of
//!   strings, `"a" | "b"`, is read and reported with the enum to declare in its place.
//!   A `?` after a type makes it optional (`T?`); a second one, or `??` right after a
//!   type, is one error and the type still reads as `T?`. A `?` anywhere else is
//!   reported with the `??` and `T?` it may have meant.
//! - **Proc types (§5.1, §8.1)** go wherever a type goes. A return arrow after one
//!   belongs to it, so `proc() -> proc(x: int) -> bool` returns a proc, and `?` binds to
//!   the nearest type: `proc() -> bool?` returns a `bool?`, and an optional proc that
//!   returns something is written `(proc() -> bool)?`. A type in parentheses is the type
//!   itself, so `-> (T)?` returns a `T?`; a `?` after a list of several return types is
//!   one error, its marks eaten, so nothing reads it as an optional proc.
//! - **Comparisons never chain (§6.1).** `a < b < c` is one error spanning the chain;
//!   the chain still folds left so nothing cascades. Every other level associates
//!   left to right, `??` included.
//! - **`else`** must follow `}` on the same line (§7.4). One on the next line is
//!   reported and still attached, so the branch is not lost.
//! - **Other languages' keywords** get one error each, with a hint writing the v2 form:
//!   `let`, `var` or `const` then a name (a local `x := v` in a block, where it is read
//!   as one; a constant `X :: v` at the top level, where it is dropped), `fn`, `def`,
//!   `function` or `func` then a name at the top level, `while` then a condition, and
//!   `elif` or `elsif` then a condition after an `if`'s block, read as `else if`. Each
//!   needs a shape no v2 code has, a word right before a name or value, so a local
//!   named `while` keeps working.
//! - **Nesting** deeper than [`MAX_DEPTH`] levels of brackets, blocks, bodies,
//!   `else if`s, operator chains and `#{…}` interpolations is one error, so neither the
//!   parser's recursion nor the tree's recursive `Drop` can run a thread's stack out.
//!   The lexer stops a `#{…}` at the same bound, and the two report one error per file
//!   between them.
//! - **Broken lists.** An item of a bracketed list that does not read is skipped to its
//!   `,` and the list reads on. A list or map literal that broke is an `Error`, as a
//!   broken `( )` is, so the checker never takes it for an empty or partial literal. An
//!   argument whose value does not read keeps its place, an `Error` standing in, and a
//!   parameter whose type or default does not read keeps its name, untyped (a slot's
//!   parameter typed `Error`), so a call is not also missing it and the body still
//!   knows it. A struct literal's field, a struct's or schema's field and a return type
//!   in parentheses whose part after the name does not read keep their place the same
//!   way, an `Error` standing in, so a literal, an instance or a `return` is not also
//!   missing them or naming an unknown one. Where the skip runs past the list's own
//!   closer, as when a `$` command takes the `)`, the item is dropped and the list ends
//!   there.
//! - **A queue's `slots N`** is an error whose hint writes `capacity N`, the key it was
//!   renamed to (§11.1). It still reads as `capacity N`, so nothing past the parser
//!   sees the old key or reports it again, and `afkd fmt` refuses the file.
//! - **Settings files** (`top.afkd`, `plugins/@scope/name.afkd`; §16.4, §17.2) go
//!   through [`parse_settings`], which reads top-level `key value` lines as a body
//!   does and reports a `package` line, an import, a declaration or a code block with
//!   statements in it, at any depth.
//! - **Trivia.** Once the tree is built, a last pass puts every comment and the blank
//!   lines between nodes on the node they belong to, as [`Trivia`](crate::ast::Trivia)
//!   documents; nothing about the parse itself depends on them.
//! - **No double reports.** A token the lexer already rejected is never reported
//!   again, and nor is anything starting inside a lexical error's span, such as the
//!   inside of an unterminated `#{`.

use crate::ast::{
    Arg, AssignOp, BinaryOp, Block, Body, Daemon, Decl, DeclValue, DefKind, Definition, Else,
    EnumDecl, EnumMember, Expr, ExprKind, FieldDecl, FieldInit, File, ForHead, ForIter, ForStmt,
    Ident, IfStmt, Import, ImportKind, InstanceDecl, Item, MapEntry, MapKey, Member, ParallelBody,
    Param, Proc, ProcType, QName, SchemaDecl, SchemaField, Setting, SettingValue, Slot, SlotParam,
    Stmt, StmtKind, StrKind, StrLit, StrPart, StructDecl, Trivia, Type, TypeKind, UnaryOp,
};
use crate::collection;
use crate::diag::{Diagnostic, Span};
use crate::lexer::{lex, Interp, Keyword, Segment, Token, TokenKind, DOLLAR_HINT};
use crate::naming::Case;
use crate::suggest::{shortened, snippet};
use crate::trivia;

/// How deep brackets, blocks, bodies, operator chains and interpolations may nest, and
/// a constant's value and its type (consts.rs). A tree this deep takes the whole load,
/// parse to IR, about 4 MiB of stack in a debug build, parsing alone 2–3 MiB, and under
/// 1 MiB optimized: inside [`LOAD_STACK`].
pub const MAX_DEPTH: usize = 256;

/// The stack a thread that loads a config gets: the main thread's default. A tree
/// nested [`MAX_DEPTH`] deep needs more than a default 2 MiB thread has in a debug
/// build. A constant chain of any length costs no stack per link, so nothing else
/// grows it.
pub const LOAD_STACK: usize = 8 << 20;

/// "nesting deeper than [`MAX_DEPTH`]" at `span`; the lexer reports a `#{…}` nested
/// past it with the same error.
pub(crate) fn nesting_too_deep(span: Span) -> Diagnostic {
    Diagnostic::error(span, format!("nesting deeper than {MAX_DEPTH}")).hint(format!(
        "brackets, blocks, bodies, operator chains and interpolations nest at most {MAX_DEPTH} deep"
    ))
}

/// What [`parse`] returns: the tree, and every lexical and syntax error, in source
/// order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    /// The file, as much of it as could be read.
    pub file: File,
    /// Every error in the file, ordered by where it starts.
    pub diagnostics: Vec<Diagnostic>,
}

/// Parses one package file's text.
pub fn parse(src: &str) -> Parsed {
    let (mut file, diagnostics, rest) = run(src, |parser| parser.file());
    trivia::attach_file(&mut file, src, &rest.tokens, &rest.comments);
    Parsed { file, diagnostics }
}

/// What [`parse_settings`] returns: the settings, and every lexical and syntax error,
/// in source order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSettings {
    /// The file's settings, as much of them as could be read; its span is the whole
    /// file.
    pub body: Body,
    /// Every error in the file, ordered by where it starts.
    pub diagnostics: Vec<Diagnostic>,
}

/// Parses a settings-only file's text: `top.afkd` (§17.2) or a plugin config file
/// (§16.4), which hold `key value` settings and no `package` line, import, declaration
/// or code.
pub fn parse_settings(src: &str) -> ParsedSettings {
    let (mut body, diagnostics, rest) = run(src, |parser| {
        let body = parser.settings_file();
        reject_code(&body, &mut parser.diags);
        body
    });
    trivia::attach_settings(&mut body, src, &rest.tokens, &rest.comments);
    ParsedSettings { body, diagnostics }
}

/// What a parse leaves for the trivia pass: the file's top-level tokens and the spans of
/// its comments.
struct Rest {
    tokens: Vec<Token>,
    comments: Vec<Span>,
}

/// Lexes `src`, parses its tokens with `top`, and returns the result with the lexical
/// and syntax errors merged in source order, none starting inside a lexical error, and
/// what the trivia pass needs.
fn run<T>(src: &str, top: impl FnOnce(&mut Parser<'_>) -> T) -> (T, Vec<Diagnostic>, Rest) {
    let lexed = lex(src);
    let broken: Vec<Span> = lexed.diagnostics.iter().map(|d| d.span).collect();
    let mut parser = Parser::new(src, lexed.tokens, &broken, 0, false);
    // The lexer's report of a `#{…}` nested too deep is the file's one.
    parser.too_deep = lexed.too_deep;
    let out = top(&mut parser);
    let mut diagnostics = lexed.diagnostics;
    diagnostics.extend(parser.diags.into_iter().filter(|d| {
        !broken
            .iter()
            .any(|b| b.start <= d.span.start && d.span.start < b.end)
    }));
    diagnostics.sort_by_key(|d| d.span.start);
    let rest = Rest {
        tokens: parser.tokens,
        comments: lexed.comments,
    };
    (out, diagnostics, rest)
}

/// Reports each code slot, and each code block with statements, in `body`, at any
/// depth: a settings file holds no code. Empty braces stay legal, since they also read
/// as an empty map or body.
fn reject_code(body: &Body, diags: &mut Vec<Diagnostic>) {
    let no_code = |span| {
        Diagnostic::error(span, "a settings file holds no code")
            .hint("code lives in the config tree's services; this file takes `key value` settings")
    };
    for setting in &body.settings {
        match &setting.value {
            SettingValue::Block(block) if !block.stmts.is_empty() => {
                diags.push(no_code(block.span));
            }
            SettingValue::Slot(slot) => diags.push(no_code(slot.span)),
            SettingValue::Body(inner) => reject_code(inner, diags),
            _ => {}
        }
    }
}

/// A diagnostic has been pushed; the caller recovers.
struct Bail;

type PResult<T> = Result<T, Bail>;

/// What follows an `if`'s block.
enum Follows {
    Nothing,
    Else,
    /// Another language's `elif` or `elsif`, already reported, standing for `else if`.
    Elif,
}

/// What a `proc(…)` type is read as.
#[derive(Clone, Copy)]
enum ProcTypeAt {
    /// A type like any other (§5.1): a proc value's.
    Type,
    /// A schema field's whole type: a code slot's signature (§5.11).
    Slot,
}

/// Whose return types are read, which decides how a `?` after several is met.
#[derive(Clone, Copy)]
enum RetsAt {
    /// A proc declaration's.
    Decl,
    /// A proc type's, starting at its `proc`.
    Type(usize),
    /// A schema slot's, which reports any `?` after it itself.
    Slot,
}

/// The bracketed, comma-separated lists, which share the §2.6 comma rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Noun {
    List,
    Map,
    Args,
    Params,
    /// A proc's `-> (A, B)` return types.
    Returns,
    /// A struct's fields, declared or set in a literal.
    Fields,
    /// An enum's members.
    Members,
}

impl Noun {
    fn open(self) -> &'static str {
        match self {
            Noun::List => "[",
            Noun::Map | Noun::Fields | Noun::Members => "{",
            Noun::Args | Noun::Params | Noun::Returns => "(",
        }
    }

    fn close(self) -> TokenKind {
        match self {
            Noun::List => TokenKind::RBracket,
            Noun::Map | Noun::Fields | Noun::Members => TokenKind::RBrace,
            Noun::Args | Noun::Params | Noun::Returns => TokenKind::RParen,
        }
    }

    fn close_str(self) -> &'static str {
        match self {
            Noun::List => "]",
            Noun::Map | Noun::Fields | Noun::Members => "}",
            Noun::Args | Noun::Params | Noun::Returns => ")",
        }
    }

    /// What its items are called, in "missing `,` between …".
    fn items(self) -> &'static str {
        match self {
            Noun::List => "list items",
            Noun::Map => "map entries",
            Noun::Args => "arguments",
            Noun::Params => "parameters",
            Noun::Returns => "return types",
            Noun::Fields => "fields",
            Noun::Members => "members",
        }
    }

    /// What the whole is called, in "trailing `,` in a one-line …".
    fn whole(self) -> &'static str {
        match self {
            Noun::List => "list",
            Noun::Map => "map",
            Noun::Args => "argument list",
            Noun::Params => "parameter list",
            Noun::Returns => "return type list",
            Noun::Fields => "field list",
            Noun::Members => "member list",
        }
    }

    /// The whole with its article.
    fn a_whole(self) -> &'static str {
        match self {
            Noun::List => "a list",
            Noun::Map => "a map",
            Noun::Args => "an argument list",
            Noun::Params => "a parameter list",
            Noun::Returns => "a return type list",
            Noun::Fields => "a field list",
            Noun::Members => "a member list",
        }
    }

    /// Whether `kind` can start one of its items, so a missing `,` before it is the
    /// likely mistake.
    fn starts_item(self, kind: &TokenKind) -> bool {
        match self {
            Noun::List | Noun::Args => starts_expr(kind),
            Noun::Map => matches!(kind, TokenKind::Ident(_) | TokenKind::Str(_)),
            Noun::Fields | Noun::Members => matches!(kind, TokenKind::Ident(_)),
            Noun::Params => matches!(kind, TokenKind::Ident(_) | TokenKind::Tilde),
            Noun::Returns => matches!(kind, TokenKind::Ident(_)),
        }
    }
}

/// One piece of a bracketed list, for the §2.6 line test: the opener, an item, a
/// comma or the closer.
struct Piece {
    span: Span,
    /// The piece ends in a backtick string's closing fence.
    fenced: bool,
}

impl Piece {
    fn token(span: Span) -> Self {
        Self {
            span,
            fenced: false,
        }
    }
}

/// A bracketed list's pieces as they come, folded for the §2.6 line test rather than
/// kept.
struct Pieces {
    last: Piece,
    /// Where the piece before `last` ends.
    before: usize,
    /// A line break sits between two of the pieces so far.
    spans_lines: bool,
}

impl Pieces {
    fn new(open: Span) -> Self {
        Self {
            last: Piece::token(open),
            before: open.start,
            spans_lines: false,
        }
    }

    fn push(&mut self, src: &str, piece: Piece) {
        let gap = &src[self.last.span.end..piece.span.start];
        // A closing fence ends its line, so that line break is the string's own.
        let gap = match self.last.fenced {
            true => gap.split_once('\n').map_or("", |(_, rest)| rest),
            false => gap,
        };
        self.spans_lines |= gap.contains('\n');
        self.before = self.last.span.end;
        self.last = piece;
    }
}

struct Parser<'s> {
    src: &'s str,
    tokens: Vec<Token>,
    /// For each token that opens a bracket, the index of the first closer, of any kind,
    /// that brings the nesting back to where it was; `usize::MAX` for every other token
    /// and for an opener no closer matches.
    closers: Vec<usize>,
    pos: usize,
    /// The end of the last token consumed, where a node being built ends.
    last_end: usize,
    diags: Vec<Diagnostic>,
    /// The spans of the file's lexical errors.
    broken: &'s [Span],
    /// Current nesting, against [`MAX_DEPTH`].
    depth: usize,
    /// "nesting deeper than [`MAX_DEPTH`]" has been reported.
    too_deep: bool,
    /// Inside a map literal's braces, where line breaks are insignificant (§2.3).
    map_depth: usize,
    /// Parsing one `#{…}`, whose end reads as its `}`.
    in_interp: bool,
}

impl<'s> Parser<'s> {
    fn new(
        src: &'s str,
        tokens: Vec<Token>,
        broken: &'s [Span],
        depth: usize,
        in_interp: bool,
    ) -> Self {
        debug_assert!(matches!(
            tokens.last().map(|t| &t.kind),
            Some(TokenKind::Eof)
        ));
        Self {
            src,
            closers: closers(&tokens),
            tokens,
            pos: 0,
            last_end: 0,
            diags: Vec::new(),
            broken,
            depth,
            too_deep: false,
            map_depth: 0,
            in_interp,
        }
    }

    // --- Tokens -------------------------------------------------------------------

    /// The index of the `n`th token from here, stepping over line breaks inside a
    /// map; `Eof` once past the end.
    fn index(&self, n: usize) -> usize {
        let eof = self.tokens.len() - 1;
        let (mut i, mut left) = (self.pos, n);
        loop {
            if i >= eof {
                return eof;
            }
            if self.map_depth > 0 && self.tokens[i].kind == TokenKind::Newline {
                i += 1;
                continue;
            }
            if left == 0 {
                return i;
            }
            left -= 1;
            i += 1;
        }
    }

    fn peek(&self) -> &Token {
        &self.tokens[self.index(0)]
    }

    fn peek_kind(&self) -> &TokenKind {
        &self.peek().kind
    }

    fn nth(&self, n: usize) -> &TokenKind {
        &self.tokens[self.index(n)].kind
    }

    fn at(&self, kind: &TokenKind) -> bool {
        self.peek_kind() == kind
    }

    fn at_kw(&self, kw: Keyword) -> bool {
        self.at(&TokenKind::Kw(kw))
    }

    /// Whether the next token ends a statement, setting or declaration.
    fn at_terminator(&self) -> bool {
        matches!(
            self.peek_kind(),
            TokenKind::Newline | TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
        )
    }

    /// Consumes the next token, returning its span; at `Eof`, stays there.
    fn bump(&mut self) -> Span {
        let i = self.index(0);
        let token = &self.tokens[i];
        let span = token.span;
        if token.kind != TokenKind::Eof {
            self.pos = i + 1;
            self.last_end = span.end;
        }
        span
    }

    /// [`bump`](Self::bump), returning a copy of the token.
    fn bump_token(&mut self) -> Token {
        let token = self.peek().clone();
        self.bump();
        token
    }

    /// Consumes the next raw token, line breaks in a map included.
    fn advance(&mut self) {
        if self.tokens[self.pos].kind != TokenKind::Eof {
            self.last_end = self.tokens[self.pos].span.end;
            self.pos += 1;
        }
    }

    fn eat(&mut self, kind: &TokenKind) -> Option<Span> {
        self.at(kind).then(|| self.bump())
    }

    fn expect(&mut self, kind: &TokenKind, what: &str) -> PResult<Span> {
        match self.eat(kind) {
            Some(span) => Ok(span),
            None => Err(self.expected(what)),
        }
    }

    fn ident(&mut self, what: &str) -> PResult<Ident> {
        match self.peek_kind() {
            TokenKind::Ident(name) => {
                let name = name.clone();
                let span = self.bump();
                Ok(Ident { name, span })
            }
            &TokenKind::Kw(kw) => Err(self.reserved(what, kw)),
            _ => Err(self.expected(what)),
        }
    }

    /// From `start` to the end of what was consumed last.
    fn since(&self, start: usize) -> Span {
        Span::new(start, self.last_end.max(start))
    }

    // --- Errors and recovery ------------------------------------------------------

    /// How a message names `token`.
    fn describe(&self, token: &Token) -> String {
        match &token.kind {
            TokenKind::Str(_) => "a string".into(),
            TokenKind::Fenced(_) => "a backtick string".into(),
            TokenKind::Shell(_) => "a `$` line".into(),
            TokenKind::Newline => "a line break".into(),
            TokenKind::Eof if self.in_interp => "`}`".into(),
            TokenKind::Eof => "the end of the file".into(),
            _ => format!("`{}`", &self.src[token.span.start..token.span.end]),
        }
    }

    /// Reports the next token as out of place, through `diag` unless it is one the
    /// lexer already rejected or a range operator, which get their own message.
    fn unexpected(&mut self, diag: impl FnOnce(Span, String) -> Diagnostic) {
        let token = self.peek();
        let span = token.span;
        let diag = match token.kind {
            TokenKind::Invalid => return,
            TokenKind::DotDotLt => Diagnostic::error(span, "unexpected `..<`")
                .hint("`..<` makes a range only in a `for` head: `for i in 0..<n`"),
            TokenKind::Tilde => Diagnostic::error(span, "unexpected `~`").hint(
                "`~` makes a jitter range only as a setting's value, `poll_interval 1m~3m`, \
                 or marks a named-only parameter: `proc(~at: int)`",
            ),
            TokenKind::Pipe => Diagnostic::error(span, "unexpected `|`").hint("`||` is logical or"),
            TokenKind::Question => Diagnostic::error(span, "unexpected `?`")
                .hint("`??` gives a fallback for nil; `T?` is an optional type"),
            _ => diag(span, self.describe(token)),
        };
        self.diags.push(diag);
    }

    /// Reports "expected {what}, found …" at the next token.
    fn expected(&mut self, what: &str) -> Bail {
        self.unexpected(|span, found| {
            Diagnostic::error(span, format!("expected {what}, found {found}"))
        });
        Bail
    }

    /// Reports "expected {what}, found …" at the next token, with `hint` saying what to
    /// write there.
    fn expected_hint(&mut self, what: &str, hint: String) -> Bail {
        self.unexpected(|span, found| {
            Diagnostic::error(span, format!("expected {what}, found {found}")).hint(hint)
        });
        Bail
    }

    /// Reports keyword `kw`, the next token, where {what}, a name, is expected. Not
    /// through [`Self::unexpected`], so a keyword here reads as a name that is taken
    /// rather than an operator out of place.
    fn reserved(&mut self, what: &str, kw: Keyword) -> Bail {
        let span = self.peek().span;
        let word = kw.as_str();
        self.diags.push(
            Diagnostic::error(span, format!("expected {what}, found `{word}`"))
                .hint(format!("`{word}` is a reserved word; pick another name")),
        );
        Bail
    }

    /// Reports `token`, a closer, as closing nothing.
    fn unmatched(&mut self, token: &Token) {
        let opener = match token.kind {
            TokenKind::RParen => "(",
            TokenKind::RBracket => "[",
            _ => "{",
        };
        self.diags.push(
            Diagnostic::error(token.span, format!("unmatched {}", self.describe(token))).hint(
                format!("nothing before it opens it: delete it, or add the `{opener}` it closes"),
            ),
        );
    }

    /// Ends a declaration, setting or statement: a line break or `;`, or before a `}`
    /// or the end. Anything else is a second one on the same line.
    fn term(&mut self, what: &str) {
        match self.peek_kind() {
            TokenKind::Newline => {
                self.bump();
            }
            TokenKind::Semi => {
                self.bump();
                self.eat(&TokenKind::Newline);
            }
            TokenKind::RBrace | TokenKind::Eof => {}
            TokenKind::RParen | TokenKind::RBracket => {
                let token = self.peek().clone();
                self.unmatched(&token);
                self.resync();
            }
            _ => {
                self.unexpected(|span, _| {
                    Diagnostic::error(span, format!("missing `;` between two {what} on one line"))
                        .hint("separate them with `;`, or put each on its own line")
                });
                self.resync();
            }
        }
    }

    /// Skips to the next line break or `;` (consumed), or to the `}` closing the
    /// current block (left for its owner), stepping over whole bracketed groups.
    fn resync(&mut self) {
        let mut depth = 0usize;
        loop {
            match self.tokens[self.pos].kind {
                TokenKind::Eof => return,
                TokenKind::Newline | TokenKind::Semi if depth == 0 => {
                    let semi = self.tokens[self.pos].kind == TokenKind::Semi;
                    self.advance();
                    if semi && self.tokens[self.pos].kind == TokenKind::Newline {
                        self.advance();
                    }
                    return;
                }
                TokenKind::RBrace if depth == 0 => return,
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
            self.advance();
        }
    }

    /// Skips past the `close` that ends the group being read, stepping over nested
    /// groups; stops before a `}` that closes an enclosing block.
    fn skip_to_closer(&mut self, close: &TokenKind) {
        let mut depth = 0usize;
        loop {
            let kind = &self.tokens[self.pos].kind;
            match kind {
                TokenKind::Eof => return,
                kind if depth == 0 && kind == close => {
                    self.advance();
                    return;
                }
                TokenKind::RBrace if depth == 0 => return,
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
            self.advance();
        }
    }

    /// Skips to the end of the comma-list item being read, in a list closed by
    /// `close`: before the next `,` or `close` outside nested groups, or a `}` that
    /// closes an enclosing block.
    fn skip_to_item_end(&mut self, close: &TokenKind) {
        let mut depth = 0usize;
        loop {
            let kind = &self.tokens[self.pos].kind;
            match kind {
                TokenKind::Eof => return,
                kind if depth == 0 && (kind == close || *kind == TokenKind::Comma) => return,
                TokenKind::RBrace if depth == 0 => return,
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
            self.advance();
        }
    }

    /// Skips a comma-list item that failed to parse to its end, as
    /// [`skip_to_item_end`](Self::skip_to_item_end) does, so the item can keep its place.
    /// Bails where the skip ran past the list's own end, to an enclosing `}` or the end
    /// of the file, so the list ends there as a broken one.
    fn recover_item(&mut self, close: &TokenKind) -> PResult<()> {
        self.skip_to_item_end(close);
        match self.peek_kind() {
            kind if kind == close || *kind == TokenKind::Comma => Ok(()),
            _ => Err(Bail),
        }
    }

    /// Reads a part of a comma-list item, in a list closed by `close`, through `read`.
    /// One that fails to parse is skipped to the item's end and what `error` builds over
    /// the skipped span stands in, so the item keeps its place; bails where the skip ran
    /// past the list's end, as [`recover_item`](Self::recover_item) does.
    fn item_part<T>(
        &mut self,
        close: &TokenKind,
        read: impl FnOnce(&mut Self) -> PResult<T>,
        error: impl FnOnce(Span) -> T,
    ) -> PResult<T> {
        let start = self.peek().span.start;
        match read(self) {
            Ok(part) => Ok(part),
            Err(Bail) => {
                self.recover_item(close)?;
                Ok(error(self.since(start)))
            }
        }
    }

    /// An expression as a part of a comma-list item, an `Error` standing in for one that
    /// fails to parse, as [`item_part`](Self::item_part) reads it.
    fn item_expr(&mut self, close: &TokenKind) -> PResult<Expr> {
        self.item_part(close, Self::expr, |span| Expr::new(ExprKind::Error, span))
    }

    /// A type, of the one named `owner`, as a part of a comma-list item, an `Error`
    /// standing in for one that fails to parse, as [`item_part`](Self::item_part) reads
    /// it.
    fn item_ty(&mut self, owner: Option<&str>, close: &TokenKind) -> PResult<Type> {
        self.item_part(close, |p| p.ty(owner), error_type)
    }

    fn unclosed(&mut self, open: Span, opener: &str, closer: &str) {
        self.diags.push(
            Diagnostic::error(open, format!("unclosed `{opener}`"))
                .hint(format!("close it with `{closer}`")),
        );
    }

    /// Goes one level deeper, or reports "nesting deeper than [`MAX_DEPTH`]" (once) and
    /// bails.
    fn enter(&mut self) -> PResult<()> {
        if self.depth >= MAX_DEPTH {
            if !self.too_deep {
                self.too_deep = true;
                let span = self.peek().span;
                self.diags.push(nesting_too_deep(span));
            }
            return Err(Bail);
        }
        self.depth += 1;
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    // --- File and declarations ----------------------------------------------------

    fn file(&mut self) -> File {
        let mut imports = Vec::new();
        loop {
            if self.at_kw(Keyword::Package) {
                self.package_line();
                self.resync();
            } else if self.at_kw(Keyword::Import) {
                self.import_line(&mut imports);
            } else {
                break;
            }
        }
        let mut items = Vec::new();
        loop {
            match self.peek_kind() {
                TokenKind::Eof => break,
                TokenKind::Newline => {
                    self.bump();
                }
                TokenKind::RBrace => {
                    let token = self.bump_token();
                    self.unmatched(&token);
                }
                TokenKind::Kw(Keyword::Import) => {
                    let span = self.peek().span;
                    self.diags.push(
                        Diagnostic::error(span, "imports come before any declaration")
                            .hint("move it up, before the first declaration"),
                    );
                    self.import_line(&mut imports);
                }
                _ => match self.item() {
                    Ok(item) => {
                        items.push(item);
                        self.term("declarations");
                    }
                    Err(Bail) => self.resync(),
                },
            }
        }
        File {
            imports,
            items,
            span: Span::new(0, self.src.len()),
            end: Trivia::NONE,
        }
    }

    /// A settings-only file: `key value` lines to the end, each other top-level form
    /// reported and skipped.
    fn settings_file(&mut self) -> Body {
        const SETTINGS_ONLY: &str = "`top.afkd` and plugin config files hold settings only";
        let mut settings = Vec::new();
        loop {
            let span = self.peek().span;
            match self.peek_kind() {
                TokenKind::Eof => break,
                TokenKind::Newline => {
                    self.bump();
                }
                TokenKind::RBrace => {
                    let token = self.bump_token();
                    self.unmatched(&token);
                }
                TokenKind::Kw(Keyword::Import) => {
                    self.diags.push(
                        Diagnostic::error(span, "a settings file has no imports")
                            .hint(SETTINGS_ONLY),
                    );
                    self.resync();
                }
                TokenKind::Ident(_) if self.at_decl() => {
                    self.diags.push(
                        Diagnostic::error(span, "a settings file declares nothing")
                            .hint("write `key value`"),
                    );
                    self.resync();
                }
                _ => match self.setting() {
                    Ok(setting) => {
                        settings.push(setting);
                        self.term("settings");
                    }
                    Err(Bail) => self.resync(),
                },
            }
        }
        Body {
            settings,
            span: Span::new(0, self.src.len()),
            end: Trivia::NONE,
        }
    }

    /// Whether the identifier here starts a declaration: `name ::`.
    fn at_decl(&self) -> bool {
        self.nth(1) == &TokenKind::ColonColon
    }

    /// A `package` line, which no file has: its directory names its package (§2.1).
    /// Consumes `package` and the name after it, if any, and reports them with a hint
    /// quoting what the file goes on with once the line is gone; the caller resyncs.
    fn package_line(&mut self) -> Bail {
        let start = self.bump().start;
        if matches!(self.tokens[self.pos].kind, TokenKind::Ident(_)) {
            self.advance();
        }
        let span = self.since(start);
        let diagnostic =
            Diagnostic::error(span, "a file's package is its directory; delete this line");
        self.diags
            .push(match after_package_line(self.src, span.end) {
                Some((at, text)) => diagnostic.hint_at(
                    format!("without it, the file goes on with `{}`", shortened(text)),
                    at,
                ),
                None => diagnostic.hint("nothing follows it in the file"),
            });
        Bail
    }

    fn import_line(&mut self, imports: &mut Vec<Import>) {
        match self.import() {
            Ok(import) => {
                imports.push(import);
                self.term("declarations");
            }
            Err(Bail) => self.resync(),
        }
    }

    /// `import "path" [as alias]`: a package, `core:fs` or `@scope/name` (§3.4).
    fn import(&mut self) -> PResult<Import> {
        let start = self.bump().start;
        if !matches!(self.peek_kind(), TokenKind::Str(_)) {
            return Err(self.expected("the import path, a string"));
        }
        let lit = self.str_lit();
        let path = match lit.plain() {
            Some(path) if path.is_empty() => {
                self.diags.push(
                    Diagnostic::error(lit.span, "an import path is empty")
                        .hint("name a directory under the config root, as in import \"shared\""),
                );
                path
            }
            Some(path) => path,
            None => {
                self.diags.push(
                    Diagnostic::error(lit.span, "an import path is a plain string")
                        .hint("an import names a package or plugin; it cannot interpolate"),
                );
                String::new()
            }
        };
        let kind = if path.starts_with('@') {
            ImportKind::Plugin
        } else if collection::is_std_path(&path) {
            ImportKind::Std
        } else {
            ImportKind::Package
        };
        let alias = if matches!(self.peek_kind(), TokenKind::Ident(word) if word == "as") {
            self.bump();
            Some(self.ident("the name to import it as")?)
        } else {
            None
        };
        Ok(Import {
            path,
            path_span: lit.span,
            kind,
            alias,
            span: self.since(start),
            trivia: Trivia::NONE,
        })
    }

    /// A declaration or `daemon` block.
    fn item(&mut self) -> PResult<Item> {
        match self.peek_kind() {
            TokenKind::Kw(Keyword::For) => Err(self.top_level_for()),
            TokenKind::Ident(word) if word == "daemon" && self.nth(1) == &TokenKind::LBrace => {
                let start = self.bump().start;
                let body = self.body()?;
                Ok(Item::Daemon(Daemon {
                    body,
                    span: self.since(start),
                    trivia: Trivia::NONE,
                }))
            }
            TokenKind::Ident(word)
                if matches!(word.as_str(), "let" | "var" | "const")
                    && matches!(self.nth(1), TokenKind::Ident(_)) =>
            {
                Err(self.foreign_constant())
            }
            TokenKind::Ident(word)
                if matches!(word.as_str(), "fn" | "def" | "function" | "func")
                    && matches!(self.nth(1), TokenKind::Ident(_)) =>
            {
                Err(self.foreign_proc())
            }
            TokenKind::Ident(_) => self.decl().map(Item::Decl),
            TokenKind::Kw(Keyword::Package) => Err(self.package_line()),
            &TokenKind::Kw(kw) if self.nth(1) == &TokenKind::ColonColon => {
                Err(self.reserved("a declaration", kw))
            }
            _ => Err(self.expected("a declaration")),
        }
    }

    /// `name :: value`.
    fn decl(&mut self) -> PResult<Decl> {
        let name = self.ident("a declaration")?;
        if self.eat(&TokenKind::ColonColon).is_none() {
            let written = &name.name;
            let what = format!("`::` after `{written}`");
            if matches!(self.peek_kind(), TokenKind::Eq | TokenKind::ColonEq) {
                let hint = format!("a top-level name is declared with `::`: {written} :: …");
                return Err(self.expected_hint(&what, hint));
            }
            return Err(self.expected(&what));
        }
        let value = match self.peek_kind() {
            TokenKind::Kw(Keyword::Proc) => DeclValue::Proc(self.proc(&name.name)?),
            TokenKind::Kw(Keyword::Struct) => DeclValue::Struct(self.struct_decl()?),
            TokenKind::Kw(Keyword::Enum) => DeclValue::Enum(self.enum_decl()?),
            TokenKind::Kw(Keyword::Schema) => DeclValue::Schema(self.schema_decl()?),
            TokenKind::Ident(word) => match self.def_kind(word) {
                Some(kind) => DeclValue::Def(self.definition(kind)?),
                None if self.at_instance() => DeclValue::Instance(self.instance()?),
                None => DeclValue::Const(self.expr()?),
            },
            _ => DeclValue::Const(self.expr()?),
        };
        Ok(Decl {
            span: self.since(name.span.start),
            name,
            value,
            trivia: Trivia::NONE,
        })
    }

    /// The definition kind `word`, the next token, starts. `queue` and `sandbox` are
    /// also a namespace and a prelude call, so only a bare one or one with a body is
    /// a definition; `agent` and `service` always are.
    fn def_kind(&self, word: &str) -> Option<DefKind> {
        let bare = matches!(
            self.nth(1),
            TokenKind::LBrace
                | TokenKind::Newline
                | TokenKind::Semi
                | TokenKind::RBrace
                | TokenKind::Eof
        );
        match word {
            "queue" if bare => Some(DefKind::Queue),
            "sandbox" if bare => Some(DefKind::Sandbox),
            "agent" => Some(DefKind::Agent),
            "service" => Some(DefKind::Service),
            _ => None,
        }
    }

    /// `queue`, `sandbox`, `agent(kind)` or `service(kind)`, at the kind word, then an
    /// optional body.
    fn definition(&mut self, kind: DefKind) -> PResult<Definition> {
        let kind_span = self.bump();
        let arg = if matches!(kind, DefKind::Agent | DefKind::Service) {
            if !self.at(&TokenKind::LParen) {
                let example = match kind {
                    DefKind::Agent => "agent(claude)",
                    _ => "service(interval)",
                };
                let what = format!("`(` and the {} kind, as in `{example}`", kind.as_str());
                return Err(self.expected(&what));
            }
            self.bump();
            let arg = self.qname("the kind")?;
            self.expect(&TokenKind::RParen, "`)`")?;
            Some(arg)
        } else {
            None
        };
        let mut body = if self.at(&TokenKind::LBrace) {
            Some(self.body()?)
        } else {
            None
        };
        // The old key is rewritten as well as reported, so the checker reads the value
        // (a `capacity 0` still warns) and never adds an unknown-setting error.
        if let (DefKind::Queue, Some(body)) = (kind, &mut body) {
            for setting in body.settings.iter_mut().filter(|s| s.key.name == "slots") {
                self.diags.push(
                    Diagnostic::error(setting.key.span, "slots is now capacity")
                        .hint("write capacity"),
                );
                setting.key.name = "capacity".to_string();
            }
        }
        Ok(Definition {
            kind,
            kind_span,
            arg,
            body,
            span: self.since(kind_span.start),
        })
    }

    /// `a` or `a.b`.
    fn qname(&mut self, what: &str) -> PResult<QName> {
        let mut segments = vec![self.ident(what)?];
        while self.eat(&TokenKind::Dot).is_some() {
            segments.push(self.ident("a name after `.`")?);
        }
        let span = Span::new(segments[0].span.start, self.last_end);
        Ok(QName { segments, span })
    }

    /// `proc(params) -> T { body }` or `-> (A, B)` (§8, §7.6), declared as `name`.
    fn proc(&mut self, name: &str) -> PResult<Proc> {
        let start = self.bump().start;
        let Some(open) = self.eat(&TokenKind::LParen) else {
            return Err(self.expected("`(` and the parameters"));
        };
        let params = self.comma_list(open, Noun::Params, Self::param);
        let rets = self.rets(Some(name), RetsAt::Decl)?;
        let body = self.block()?;
        Ok(Proc {
            params,
            rets,
            body,
            span: self.since(start),
        })
    }

    /// The return types after the parameters of a proc, a proc type or a slot type, of
    /// the one named `owner`, at `at`: `-> T`, `-> (A, B)`, or none. One type in
    /// parentheses is that type, so `-> (T)?` returns a `T?`; a `?` after several is
    /// reported, every mark eaten, except in a slot field, whose own rule reports it. A
    /// type in parentheses that fails to parse is skipped and an `Error` type stands in,
    /// so the proc still returns as many values.
    fn rets(&mut self, owner: Option<&str>, at: RetsAt) -> PResult<Vec<Type>> {
        if self.eat(&TokenKind::Arrow).is_none() {
            return Ok(Vec::new());
        }
        let start = self.peek().span.start;
        let Some(open) = self.eat(&TokenKind::LParen) else {
            return Ok(vec![self.ty(owner)?]);
        };
        if self.at(&TokenKind::RParen) {
            let hint = "name the types it returns, or drop `-> ()` to return nothing";
            return Err(self.expected_hint("a return type", hint.to_string()));
        }
        let rets = self.comma_list(open, Noun::Returns, |p| {
            p.item_ty(owner, &TokenKind::RParen)
        });
        Ok(match <[Type; 1]>::try_from(rets) {
            Ok([one]) => vec![self.optional_suffix(start, one)],
            Err(rets) => {
                if !matches!(at, RetsAt::Slot) && self.at_optional_mark() {
                    self.optional_return_list(at, &rets);
                }
                rets
            }
        })
    }

    /// Whether a `?` or `??` is next.
    fn at_optional_mark(&self) -> bool {
        matches!(
            self.peek_kind(),
            TokenKind::Question | TokenKind::QuestionQuestion
        )
    }

    /// Reports the `?` after a parenthesized list of several return types `rets`, at
    /// `at`: several values are not one optional type. Every mark is eaten, so the
    /// type that holds the list reads no `?` either.
    fn optional_return_list(&mut self, at: RetsAt, rets: &[Type]) {
        let mark = self.bump();
        while self.at_optional_mark() {
            self.bump();
        }
        let optional: Vec<String> = rets
            .iter()
            .map(|ty| {
                let text = &self.src[ty.span.start..ty.span.end];
                match text.ends_with('?') {
                    true => text.to_string(),
                    false => format!("{text}?"),
                }
            })
            .collect();
        let values = format!("`-> ({})` for values that may be nil", optional.join(", "));
        let hint = match at {
            RetsAt::Type(start) => {
                let end = rets.last().map_or(mark.start, |ty| ty.span.end);
                let close = self.src[end..mark.start]
                    .find(')')
                    .map_or(end, |i| end + i + 1);
                let proc = &self.src[start..close];
                format!("write `({proc})?` for a proc that may be nil, or {values}")
            }
            RetsAt::Decl | RetsAt::Slot => format!("write {values}"),
        };
        self.diags.push(
            Diagnostic::error(mark, "several return values are not optional together").hint(hint),
        );
    }

    /// `[~] name: T`, `[~] name := default` or `[~] name: T = default` (§8.1). A type
    /// or default that fails to parse is skipped and the parameter keeps its name,
    /// untyped, so the body still knows it.
    fn param(&mut self) -> PResult<Param> {
        let start = self.peek().span.start;
        let named_only = self.eat(&TokenKind::Tilde);
        let name = self.ident("a parameter name")?;
        let (ty, default) = match self.param_tail(&name) {
            Ok(tail) => tail,
            Err(Bail) => {
                self.recover_item(&TokenKind::RParen)?;
                (None, None)
            }
        };
        Ok(Param {
            named_only,
            name,
            ty,
            default,
            span: self.since(start),
            trivia: Trivia::NONE,
        })
    }

    /// The type and default after a parameter's `name`.
    fn param_tail(&mut self, name: &Ident) -> PResult<(Option<Type>, Option<Expr>)> {
        Ok(if self.eat(&TokenKind::Colon).is_some() {
            let ty = self.ty(Some(&name.name))?;
            let default = match self.eat(&TokenKind::Eq) {
                Some(_) => Some(self.expr()?),
                None => None,
            };
            (Some(ty), default)
        } else if self.eat(&TokenKind::ColonEq).is_some() {
            (None, Some(self.expr()?))
        } else if matches!(self.peek_kind(), TokenKind::Comma | TokenKind::RParen) {
            self.diags.push(
                Diagnostic::error(
                    name.span,
                    format!("parameter `{}` needs a type or a default", name.name),
                )
                .hint(format!(
                    "write `{0}: T`, `{0} := default` or `{0}: T = default`",
                    name.name
                )),
            );
            (None, None)
        } else {
            let what = format!(
                "`:` and a type, or `:=` and a default, after `{}`",
                name.name
            );
            return Err(self.expected(&what));
        })
    }

    /// `struct { field: type, … }` (§5.8), at `struct`. Newlines inside the braces are
    /// insignificant, as in a map literal.
    fn struct_decl(&mut self) -> PResult<StructDecl> {
        let start = self.bump().start;
        let open = self.expect(&TokenKind::LBrace, "`{` and the struct's fields")?;
        self.map_depth += 1;
        let empty = self.at(&TokenKind::RBrace);
        let fields = self.comma_list(open, Noun::Fields, Self::field_decl);
        self.map_depth -= 1;
        let span = self.since(start);
        if empty {
            self.diags.push(
                Diagnostic::error(span, "a struct declares at least one field")
                    .hint("write its fields: `Name :: struct { field: type, … }`"),
            );
        }
        Ok(StructDecl {
            fields: fields.into_iter().flatten().collect(),
            span,
            end: Trivia::NONE,
        })
    }

    /// `name: type`. A default, `name: type = value` or `name := value`, is reported
    /// and read past, so the fields after it still parse. A `:`, type or default that
    /// fails to parse is skipped, an `Error` type standing in for the first two, so the
    /// field keeps its place and a literal does not also name an unknown field; a
    /// default that fails is reported as that alone.
    fn field_decl(&mut self) -> PResult<Option<FieldDecl>> {
        let name = self.ident("a field name")?;
        let ty = if self.at(&TokenKind::ColonEq) {
            None
        } else {
            Some(self.item_part(
                &TokenKind::RBrace,
                |p| {
                    p.expect(&TokenKind::Colon, "`:` and the field's type")?;
                    p.ty(Some(&name.name))
                },
                error_type,
            )?)
        };
        let span = self.since(name.span.start);
        if let Some(sign) = self
            .eat(&TokenKind::Eq)
            .or_else(|| self.eat(&TokenKind::ColonEq))
        {
            match self.expr() {
                Ok(default) => self.diags.push(
                    Diagnostic::error(
                        Span::new(sign.start, default.span.end),
                        "struct fields have no defaults",
                    )
                    .hint(
                        "every field is required: set it in each literal, and share a value \
                         through a constant, as in branch: MASTER",
                    ),
                ),
                // A default that does not read is its own error alone.
                Err(Bail) => self.recover_item(&TokenKind::RBrace)?,
            }
        }
        Ok(Some(FieldDecl {
            name,
            ty,
            span,
            trivia: Trivia::NONE,
        }))
    }

    /// `schema { field: type, … }` (§5.11), at `schema`. Newlines inside the braces are
    /// insignificant, as in a struct's.
    fn schema_decl(&mut self) -> PResult<SchemaDecl> {
        let start = self.bump().start;
        let open = self.expect(&TokenKind::LBrace, "`{` and the schema's fields")?;
        self.map_depth += 1;
        let empty = self.at(&TokenKind::RBrace);
        let fields = self.comma_list(open, Noun::Fields, Self::schema_field);
        self.map_depth -= 1;
        let span = self.since(start);
        if empty {
            self.diags.push(
                Diagnostic::error(span, "a schema declares at least one field")
                    .hint("write its fields: `Name :: schema { field: type, … }`"),
            );
        }
        Ok(SchemaDecl {
            fields,
            span,
            end: Trivia::NONE,
        })
    }

    /// `name: type`, `name: type = default` or a slot `name: proc(params) -> T`. A
    /// default without a type, a slot's default and an optional slot are reported and
    /// read past, so the fields after them still parse. A `:`, type or default that
    /// fails to parse is skipped and an `Error` stands in for it, so the field keeps its
    /// place and an instance setting it is not also an unknown setting.
    fn schema_field(&mut self) -> PResult<SchemaField> {
        let name = self.ident("a field name")?;
        if let Some(sign) = self.eat(&TokenKind::ColonEq) {
            let default = self.item_expr(&TokenKind::RBrace)?;
            self.diags.push(
                Diagnostic::error(
                    Span::new(sign.start, default.span.end),
                    format!("schema field `{}` needs a type", name.name),
                )
                .hint(format!("write `{}: T = default`", name.name)),
            );
            return Ok(SchemaField {
                span: self.since(name.span.start),
                name,
                ty: None,
                default: Some(default),
                trivia: Trivia::NONE,
            });
        }
        let ty = self.item_part(
            &TokenKind::RBrace,
            |p| p.schema_field_type(&name),
            error_type,
        )?;
        let mut default = match self.eat(&TokenKind::Eq) {
            Some(_) => Some(self.item_expr(&TokenKind::RBrace)?),
            None => None,
        };
        if let (TypeKind::Proc(slot), Some(value)) = (&ty.kind, &default) {
            let params: Vec<&str> = slot
                .params
                .iter()
                .map(|p| &self.src[p.span.start..p.span.end])
                .collect();
            self.diags.push(
                Diagnostic::error(value.span, "a slot field has no default").hint(format!(
                    "leave it out of an instance to do nothing, or write it there: `{}({}) {{ … }}`",
                    name.name,
                    params.join(", ")
                )),
            );
            default = None;
        }
        Ok(SchemaField {
            span: self.since(name.span.start),
            name,
            ty: Some(ty),
            default,
            trivia: Trivia::NONE,
        })
    }

    /// `: type` or `: proc(params) -> T` after a schema field's `name`, reporting an
    /// optional slot.
    fn schema_field_type(&mut self, name: &Ident) -> PResult<Type> {
        self.expect(&TokenKind::Colon, "`:` and the field's type")?;
        Ok(if self.at_kw(Keyword::Proc) {
            let ty = self.proc_type(Some(&name.name), ProcTypeAt::Slot)?;
            if let Some(mark) = self.eat(&TokenKind::Question) {
                self.optional_slot(mark);
            }
            ty
        } else {
            let ty = self.ty(Some(&name.name))?;
            // `(proc() -> T)?`: a proc value field would be a slot filled by name.
            if let TypeKind::Optional(inner) = &ty.kind {
                if matches!(inner.kind, TypeKind::Proc(_)) {
                    self.optional_slot(Span::new(ty.span.end - 1, ty.span.end));
                }
            }
            ty
        })
    }

    /// Reports the `?` at `mark` that makes a schema's slot field optional.
    fn optional_slot(&mut self, mark: Span) {
        self.diags.push(
            Diagnostic::error(mark, "a slot field is never optional")
                .hint("a slot that returns nothing may be left out of an instance already"),
        );
    }

    /// `proc(name: T, …) -> R` (§5.1, §8.1), at `proc`, of the parameter, field or proc
    /// named `owner`, at `at`: a proc value's type, or a schema slot's signature as a
    /// field's whole type (§5.11). A parameter without a type is reported, and read as
    /// untyped.
    fn proc_type(&mut self, owner: Option<&str>, at: ProcTypeAt) -> PResult<Type> {
        let start = self.bump().start;
        let (noun, expected) = match at {
            ProcTypeAt::Type => ("proc type", "`(` and the proc type's parameters"),
            ProcTypeAt::Slot => ("slot type", "`(` and the slot's parameters"),
        };
        let open = self.expect(&TokenKind::LParen, expected)?;
        let params = self.comma_list(open, Noun::Params, |p| p.slot_param(&TokenKind::RParen));
        for param in params.iter().filter(|p| p.ty.is_none()) {
            let name = &param.name.name;
            self.diags.push(
                Diagnostic::error(
                    param.span,
                    format!("parameter `{name}` of a {noun} needs a type"),
                )
                .hint(format!("write `{name}: T`")),
            );
        }
        let rets_at = match at {
            ProcTypeAt::Type => RetsAt::Type(start),
            ProcTypeAt::Slot => RetsAt::Slot,
        };
        let rets = self.rets(owner, rets_at)?;
        Ok(Type {
            kind: TypeKind::Proc(Box::new(ProcType { params, rets })),
            span: self.since(start),
        })
    }

    /// Whether `name :: QName {` here, after the `::`, declares an instance of a schema:
    /// the `{` on the qualified name's line, and not a struct literal's (see the module
    /// docs).
    fn at_instance(&self) -> bool {
        let mut i = self.index(0);
        loop {
            if !matches!(self.tokens[i].kind, TokenKind::Ident(_)) {
                return false;
            }
            match self.tokens[i + 1].kind {
                TokenKind::Dot => i += 2,
                TokenKind::LBrace => break,
                _ => return false,
            }
        }
        let name_end = self.tokens[i].span.end;
        let brace = i + 1;
        !self.src[name_end..self.tokens[brace].span.start].contains('\n')
            && !self.struct_lit_at(brace, name_end)
    }

    /// `QName { body }`, an instance of a schema (§5.11), at the schema's name.
    fn instance(&mut self) -> PResult<InstanceDecl> {
        let schema = self.qname("a schema")?;
        let body = self.body()?;
        Ok(InstanceDecl {
            span: self.since(schema.span.start),
            schema,
            body,
        })
    }

    /// `enum { member, … }` (§5.2), at `enum`. Newlines inside the braces are
    /// insignificant, as in a struct's.
    fn enum_decl(&mut self) -> PResult<EnumDecl> {
        let start = self.bump().start;
        let open = self.expect(&TokenKind::LBrace, "`{` and the enum's members")?;
        self.map_depth += 1;
        let empty = self.at(&TokenKind::RBrace);
        let members = self.comma_list(open, Noun::Members, Self::enum_member);
        self.map_depth -= 1;
        let span = self.since(start);
        if empty {
            self.diags.push(
                Diagnostic::error(span, "an enum declares at least one member")
                    .hint("write its members: `Name :: enum { a, b }`"),
            );
        }
        Ok(EnumDecl {
            members,
            span,
            end: Trivia::NONE,
        })
    }

    fn enum_member(&mut self) -> PResult<EnumMember> {
        Ok(EnumMember {
            name: self.ident("a member name")?,
            trivia: Trivia::NONE,
        })
    }

    /// A written type (§5.1), of the parameter, field or proc named `owner`.
    fn ty(&mut self, owner: Option<&str>) -> PResult<Type> {
        self.enter()?;
        let ty = self.ty_inner(owner);
        self.leave();
        ty
    }

    fn ty_inner(&mut self, owner: Option<&str>) -> PResult<Type> {
        let start = self.peek().span.start;
        let kind = match self.peek_kind() {
            TokenKind::Str(_) => {
                let mut strings = vec![self.str_lit()];
                while self.eat(&TokenKind::Pipe).is_some() {
                    if !matches!(self.peek_kind(), TokenKind::Str(_)) {
                        return Err(self.expected("a string after `|`"));
                    }
                    strings.push(self.str_lit());
                }
                let span = self.since(start);
                self.diags.push(
                    Diagnostic::error(span, "a type is not a set of strings").hint(format!(
                        "declare an enum and name it here: `{}`",
                        enum_for(owner, &strings)
                    )),
                );
                TypeKind::Error
            }
            TokenKind::Ident(_) if self.nth(1) == &TokenKind::Dot => {
                TypeKind::Named(self.qname("a type")?)
            }
            TokenKind::Kw(Keyword::Proc) => self.proc_type(owner, ProcTypeAt::Type)?.kind,
            // A type in parentheses is the type itself (§5.1): `(proc() -> bool)?`.
            TokenKind::LParen => {
                self.bump();
                let inner = self.ty(owner)?;
                self.expect(&TokenKind::RParen, "`)`")?;
                inner.kind
            }
            TokenKind::Ident(word) => {
                let word = word.clone();
                let span = self.bump();
                match word.as_str() {
                    "int" => TypeKind::Int,
                    "float" => TypeKind::Float,
                    "bool" => TypeKind::Bool,
                    "string" => TypeKind::String,
                    "duration" => TypeKind::Duration,
                    "list" | "map" => {
                        let what = format!("`[` and the item type, as in `{word}[string]`");
                        self.expect(&TokenKind::LBracket, &what)?;
                        let item = Box::new(self.ty(owner)?);
                        self.expect(&TokenKind::RBracket, "`]`")?;
                        if word == "list" {
                            TypeKind::List(item)
                        } else {
                            TypeKind::Map(item)
                        }
                    }
                    _ => match lowercase_builtin(&word) {
                        Some(hint) => {
                            self.diags.push(
                                Diagnostic::error(span, format!("unknown type `{word}`"))
                                    .hint(hint),
                            );
                            return Err(Bail);
                        }
                        // A struct, or an unknown type: the resolver's.
                        None => TypeKind::Named(QName {
                            segments: vec![Ident { name: word, span }],
                            span,
                        }),
                    },
                }
            }
            _ => return Err(self.expected("a type")),
        };
        let ty = Type {
            kind,
            span: self.since(start),
        };
        Ok(self.optional_suffix(start, ty))
    }

    /// `ty`, which starts at `start`, with the `?` after it if there is one. A second
    /// one, or `??`, is reported once, as is any mark after a parenthesized type that is
    /// optional already, `(int?)?`.
    fn optional_suffix(&mut self, start: usize, mut ty: Type) -> Type {
        if !matches!(ty.kind, TypeKind::Optional(_)) && self.eat(&TokenKind::Question).is_some() {
            ty = Type {
                kind: TypeKind::Optional(Box::new(ty)),
                span: self.since(start),
            };
        }
        // `T??` lexes as `T` then `??`; either way the extra mark is reported once, and
        // every mark is eaten and the type read as `T?`, so nothing cascades.
        let mut reported = false;
        while self.at_optional_mark() {
            let mark = self.bump();
            let inner = match ty.kind {
                TypeKind::Optional(inner) => *inner,
                _ => ty,
            };
            if !reported {
                reported = true;
                self.diags.push(
                    Diagnostic::error(mark, "a type is optional once").hint(format!(
                        "write `{}?`",
                        &self.src[inner.span.start..inner.span.end]
                    )),
                );
            }
            ty = Type {
                kind: TypeKind::Optional(Box::new(inner)),
                span: self.since(start),
            };
        }
        ty
    }

    /// `for binds in expr` or `for binds in lo..<hi`.
    fn for_head(&mut self) -> PResult<ForHead> {
        let start = self.bump().start;
        let mut binds = vec![self.ident("a name to bind")?];
        while self.eat(&TokenKind::Comma).is_some() {
            binds.push(self.ident("a name to bind")?);
        }
        if binds.len() > 2 {
            let span = Span::new(binds[2].span.start, binds[binds.len() - 1].span.end);
            self.diags.push(
                Diagnostic::error(span, "a `for` binds one or two names").hint(
                    "`for v in xs` binds each item; `for i, v in xs` puts the index or key first",
                ),
            );
        }
        if self.eat(&TokenKind::Kw(Keyword::In)).is_none() {
            return Err(self.expected("`in`"));
        }
        let lo = self.expr()?;
        let iter = if self.eat(&TokenKind::DotDotLt).is_some() {
            let hi = self.expr()?;
            ForIter::Range { lo, hi }
        } else {
            ForIter::Expr(lo)
        };
        Ok(ForHead {
            binds,
            iter,
            span: self.since(start),
        })
    }

    // --- Braced lists of lines ----------------------------------------------------

    /// The lines of a `{ … }` whose `{` (at `open`) is consumed: each one read by
    /// `line` and terminated, recovering to the next line after an error, up to the
    /// closing `}`; and whether that `}` came before the end of the file.
    fn braced<T>(
        &mut self,
        open: Span,
        what: &str,
        mut line: impl FnMut(&mut Self) -> PResult<T>,
    ) -> (Vec<T>, bool) {
        let mut out = Vec::new();
        loop {
            match self.peek_kind() {
                TokenKind::Newline => {
                    self.bump();
                }
                TokenKind::RBrace => {
                    self.bump();
                    return (out, true);
                }
                TokenKind::Eof => {
                    self.unclosed(open, "{", "}");
                    return (out, false);
                }
                _ => match line(self) {
                    Ok(value) => {
                        out.push(value);
                        self.term(what);
                    }
                    Err(Bail) => self.resync(),
                },
            }
        }
    }

    /// A settings body `{ key value … }`, at its `{`.
    fn body(&mut self) -> PResult<Body> {
        self.enter()?;
        let open = self.bump();
        let (settings, _) = self.braced(open, "settings", Self::setting);
        self.leave();
        Ok(Body {
            settings,
            span: self.since(open.start),
            end: Trivia::NONE,
        })
    }

    /// `key value`, `key lo~hi`, `key { … }` or `key(params) { … }`. `key lo to hi`, the
    /// old jitter range, is an error whose hint writes `lo~hi`: a value followed by a name
    /// on its line is otherwise never valid, so the name `to` stays free everywhere else.
    fn setting(&mut self) -> PResult<Setting> {
        if self.at_kw(Keyword::Package) {
            return Err(self.package_line());
        }
        let key = self.ident("a setting")?;
        let value = match self.peek_kind() {
            TokenKind::LBrace => self.brace_value()?,
            TokenKind::LParen if self.at_slot() => SettingValue::Slot(self.slot()?),
            TokenKind::Newline | TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof => {
                self.diags.push(
                    Diagnostic::error(key.span, format!("setting `{}` has no value", key.name))
                        .hint(format!(
                            "write `{} value` or `{} {{ ... }}`",
                            key.name, key.name
                        )),
                );
                return Err(Bail);
            }
            _ => {
                let lo = self.expr()?;
                if self.eat(&TokenKind::Tilde).is_some() {
                    let hi = self.expr()?;
                    let span = Span::new(lo.span.start, hi.span.end);
                    SettingValue::Jitter { lo, hi, span }
                } else if matches!(self.peek_kind(), TokenKind::Ident(word) if word == "to") {
                    self.bump();
                    let hi = self.expr()?;
                    let span = Span::new(lo.span.start, hi.span.end);
                    let (low, high) = (
                        &self.src[lo.span.start..lo.span.end],
                        &self.src[hi.span.start..hi.span.end],
                    );
                    self.diags.push(
                        Diagnostic::error(span, "a jitter range is written lo~hi, not lo to hi")
                            .hint(format!("write {low}~{high}")),
                    );
                    SettingValue::Jitter { lo, hi, span }
                } else if self.at(&TokenKind::Comma) {
                    SettingValue::Expr(self.bare_list(&key, lo)?)
                } else {
                    SettingValue::Expr(lo)
                }
            }
        };
        Ok(Setting {
            span: self.since(key.span.start),
            key,
            value,
            trivia: Trivia::NONE,
        })
    }

    /// The rest of a setting's bare list `first, b, …`, at the `,` after `first`: the
    /// same list `[ first, b, … ]` reads as. A line ending in `,` carries the list onto
    /// the next line, blank and comment lines skipped. A `,` no item follows is
    /// reported, and so is one before a line that does not read as an item ending at a
    /// `,` or the line's end: the next setting, which the parser steps back to.
    fn bare_list(&mut self, key: &Ident, first: Expr) -> PResult<Expr> {
        let start = first.span.start;
        let mut items = vec![first];
        while let Some(comma) = self.eat(&TokenKind::Comma) {
            let (pos, last_end, depth, too_deep, diags) = (
                self.pos,
                self.last_end,
                self.depth,
                self.too_deep,
                self.diags.len(),
            );
            let mut wrapped = false;
            while self.eat(&TokenKind::Newline).is_some() {
                wrapped = true;
            }
            // `key { … }` on the next line is the next setting, never an item: read as
            // an expression it would be a struct literal.
            let next_setting = matches!(
                (self.peek_kind(), self.nth(1)),
                (TokenKind::Ident(_), TokenKind::LBrace)
            );
            let item = match starts_expr(self.peek_kind()) {
                true if !wrapped => Some(self.expr()?),
                true if next_setting => None,
                true => self.expr().ok().filter(|_| {
                    self.diags.len() == diags
                        && (self.at(&TokenKind::Comma) || self.at_terminator())
                }),
                false => None,
            };
            match item {
                Some(item) => items.push(item),
                None => {
                    (self.pos, self.last_end, self.depth, self.too_deep) =
                        (pos, last_end, depth, too_deep);
                    self.diags.truncate(diags);
                    self.dangling_comma(key, comma);
                    break;
                }
            }
        }
        Ok(Expr::new(ExprKind::List(items), self.since(start)))
    }

    /// Reports the `,` at `comma`, ending the bare list after `key`, as followed by no
    /// item.
    fn dangling_comma(&mut self, key: &Ident, comma: Span) {
        self.diags.push(
            Diagnostic::error(
                comma,
                format!(
                    "the list after `{}` ends in `,`, but no item follows",
                    key.name
                ),
            )
            .hint("a trailing `,` carries the list onto the next line: remove it, or write the next item there"),
        );
    }

    /// The `{ … }` after a setting's key: a map literal, a nested body or a code
    /// block, told apart by its first entry (see the module docs).
    fn brace_value(&mut self) -> PResult<SettingValue> {
        let mut i = self.index(0) + 1;
        // A `package` line is reported where it stands, by `setting` or `stmt`, so the
        // entry after it is the one that tells the braces apart.
        loop {
            match self.tokens[i].kind {
                TokenKind::Newline => i += 1,
                TokenKind::Kw(Keyword::Package) => {
                    while !matches!(
                        self.tokens[i].kind,
                        TokenKind::Newline | TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
                    ) {
                        i += 1;
                    }
                    if self.tokens[i].kind == TokenKind::Semi {
                        i += 1;
                    }
                }
                _ => break,
            }
        }
        let first = &self.tokens[i].kind;
        let second = self.tokens.get(i + 1).map(|t| &t.kind);
        let (is_map, is_body) = match (first, second) {
            (TokenKind::Ident(_), Some(TokenKind::Colon)) => (!self.typed_local_at(i), false),
            (TokenKind::Str(_), Some(TokenKind::Colon)) => (true, false),
            (TokenKind::Ident(_), Some(TokenKind::LBracket)) => (
                false,
                !self.after_brackets(i + 1).is_some_and(continues_statement),
            ),
            (TokenKind::Ident(_), Some(next)) => (false, starts_value(next)),
            _ => (false, false),
        };
        Ok(if is_map {
            SettingValue::Expr(self.expr()?)
        } else if is_body {
            SettingValue::Body(self.body()?)
        } else {
            SettingValue::Block(self.block()?)
        })
    }

    /// Whether the `(` after a setting's key opens a slot's parameter list rather than
    /// a parenthesized value (see the module docs).
    fn at_slot(&self) -> bool {
        match (self.nth(1), self.nth(2)) {
            (TokenKind::RParen, _) => true,
            (TokenKind::Ident(_), TokenKind::Comma | TokenKind::Colon | TokenKind::LBrace) => true,
            _ => self.after_brackets(self.index(0)) == Some(&TokenKind::LBrace),
        }
    }

    /// `(params) { … }`, at its `(`. A parameter list missing its `)` ends at the `{`.
    fn slot(&mut self) -> PResult<Slot> {
        let closed = self.after_brackets(self.index(0)) == Some(&TokenKind::LBrace);
        let open = self.bump();
        let params = if closed {
            self.comma_list(open, Noun::Params, |p| p.slot_param(&TokenKind::RParen))
        } else {
            self.unclosed(open, "(", ")");
            let mut params = Vec::new();
            while matches!(self.peek_kind(), TokenKind::Ident(_)) {
                params.push(self.slot_param(&TokenKind::LBrace)?);
                if self.eat(&TokenKind::Comma).is_none() {
                    break;
                }
            }
            params
        };
        let params_span = self.since(open.start);
        let body = self.block()?;
        Ok(Slot {
            params,
            params_span,
            body,
            span: self.since(open.start),
        })
    }

    /// `name` or `name: T`, in a parameter list closed by `close`. A type that fails to
    /// parse is skipped and an `Error` type stands in, so the parameter keeps its name
    /// and is not also reported as untyped.
    fn slot_param(&mut self, close: &TokenKind) -> PResult<SlotParam> {
        let name = self.ident("a parameter name")?;
        let ty = match self.eat(&TokenKind::Colon) {
            Some(_) => Some(self.item_ty(Some(&name.name), close)?),
            None => None,
        };
        Ok(SlotParam {
            span: self.since(name.span.start),
            name,
            ty,
            trivia: Trivia::NONE,
        })
    }

    /// The token after the bracket group opening at `open`, or `None` if the group
    /// never closes.
    fn after_brackets(&self, open: usize) -> Option<&TokenKind> {
        let mut depth = 0usize;
        for (i, token) in self.tokens.iter().enumerate().skip(open) {
            match token.kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth -= 1;
                    if depth == 0 {
                        return self.tokens.get(i + 1).map(|t| &t.kind);
                    }
                }
                TokenKind::Eof => return None,
                _ => {}
            }
        }
        None
    }

    // --- Statements ---------------------------------------------------------------

    /// A code block `{ statements }`.
    fn block(&mut self) -> PResult<Block> {
        if !self.at(&TokenKind::LBrace) {
            return Err(self.expected("`{`"));
        }
        self.enter()?;
        let open = self.bump();
        let (stmts, closed) = self.braced(open, "statements", Self::stmt);
        self.leave();
        Ok(Block {
            stmts,
            span: self.since(open.start),
            closed,
            end: Trivia::NONE,
        })
    }

    fn stmt(&mut self) -> PResult<Stmt> {
        let start = self.peek().span.start;
        let kind = match self.peek_kind() {
            TokenKind::Kw(Keyword::If) => StmtKind::If(self.if_stmt()?),
            TokenKind::Kw(Keyword::For) => StmtKind::For(self.for_stmt()?),
            TokenKind::Kw(Keyword::Parallel) => self.parallel()?,
            TokenKind::Kw(Keyword::With) => {
                self.bump();
                let scope = self.expr()?;
                let body = self.block()?;
                StmtKind::With { scope, body }
            }
            TokenKind::Kw(Keyword::Return) => {
                self.bump();
                let mut values = Vec::new();
                if !self.at_terminator() {
                    values.push(self.assigned()?);
                    while self.eat(&TokenKind::Comma).is_some() {
                        values.push(self.assigned()?);
                    }
                }
                StmtKind::Return(values)
            }
            TokenKind::Kw(Keyword::Break) => {
                self.bump();
                StmtKind::Break
            }
            TokenKind::LBrace => StmtKind::Block(self.block()?),
            TokenKind::Shell(_) => StmtKind::Shell(self.str_lit()),
            TokenKind::Kw(Keyword::Package) => return Err(self.package_line()),
            TokenKind::Kw(Keyword::Else) => {
                let span = self.peek().span;
                self.diags.push(
                    Diagnostic::error(span, "`else` without `if`")
                        .hint("`else` follows an `if` block's `}` on the same line"),
                );
                return Err(Bail);
            }
            TokenKind::Ident(word)
                if matches!(word.as_str(), "let" | "var" | "const")
                    && matches!(self.nth(1), TokenKind::Ident(_)) =>
            {
                self.foreign_local()?
            }
            TokenKind::Ident(word) if word == "while" && self.at_condition(1) => {
                let span = self.peek().span;
                self.foreign_keyword(
                    span,
                    "loops are bounded: write `for _ in 0..<n { … }`".to_string(),
                );
                return Err(Bail);
            }
            TokenKind::Ident(word) if word == "daemon" && self.nth(1) == &TokenKind::LBrace => {
                let span = self.bump();
                self.diags.push(
                    Diagnostic::error(
                        span,
                        "the daemon block is declared at the top level, not inside a proc or slot",
                    )
                    .hint("move it to the top level of a file of package main: the daemon finds its block only there"),
                );
                self.body()?;
                return Err(Bail);
            }
            TokenKind::Ident(word) if word == "fail" && self.at_fail_keyword() => {
                self.fail_keyword()
            }
            TokenKind::Ident(_) if self.at_decl() => StmtKind::Decl(Box::new(self.decl()?)),
            &TokenKind::Kw(kw) if self.nth(1) == &TokenKind::ColonColon => {
                return Err(self.reserved("a declaration", kw));
            }
            _ => self.expr_stmt()?,
        };
        Ok(Stmt::new(kind, self.since(start)))
    }

    /// Whether the `fail` here is written as the old keyword, `fail "reason"` or a bare
    /// `fail`: a string or the statement's end follows it.
    fn at_fail_keyword(&self) -> bool {
        matches!(
            self.nth(1),
            TokenKind::Str(_)
                | TokenKind::Fenced(_)
                | TokenKind::Newline
                | TokenKind::Semi
                | TokenKind::RBrace
                | TokenKind::Eof
        )
    }

    /// `fail "reason"` or a bare `fail`, the keyword `fail` was (lang-v2 §7.10). It is an
    /// error whose hint writes the call `fail("reason")` or `fail()`, and the statement
    /// still reads as that call, so nothing cascades: a statement of a name followed by a
    /// string or nothing is otherwise never valid, so this takes nothing a call could mean.
    fn fail_keyword(&mut self) -> StmtKind {
        let word = self.bump();
        let (args, hint) = match self.peek_kind() {
            TokenKind::Str(_) | TokenKind::Fenced(_) => {
                let lit = self.str_lit();
                let hint = match lit.kind {
                    StrKind::Fenced => {
                        "write fail(`…`), its `)` on the line after the closing backtick"
                            .to_string()
                    }
                    _ => format!("write fail({})", &self.src[lit.span.start..lit.span.end]),
                };
                let span = lit.span;
                let arg = Arg {
                    name: None,
                    value: Expr::new(ExprKind::Str(lit), span),
                    span,
                    trivia: Trivia::NONE,
                };
                (vec![arg], hint)
            }
            _ => (Vec::new(), "write fail()".to_string()),
        };
        let span = self.since(word.start);
        self.diags
            .push(Diagnostic::error(span, "`fail` is a call, not a keyword").hint(hint));
        let callee = Expr::new(ExprKind::Name("fail".to_string()), word);
        StmtKind::Expr(Expr::new(
            ExprKind::Call {
                callee: Box::new(callee),
                args,
            },
            span,
        ))
    }

    /// An expression statement, `:=`, a typed local, an assignment or a destructuring.
    fn expr_stmt(&mut self) -> PResult<StmtKind> {
        let target = self.expr()?;
        if self.at(&TokenKind::Comma) {
            return self.destructure(target);
        }
        if let (ExprKind::Name(_), TokenKind::Colon) = (&target.kind, self.peek_kind()) {
            return self.typed_local(target);
        }
        let op = match self.peek_kind() {
            TokenKind::ColonEq => None,
            TokenKind::Eq => Some(AssignOp::Set),
            TokenKind::PlusEq => Some(AssignOp::Add),
            TokenKind::MinusEq => Some(AssignOp::Sub),
            _ => return Ok(StmtKind::Expr(target)),
        };
        self.bump();
        let value = match op {
            None | Some(AssignOp::Set) => self.assigned()?,
            Some(_) => self.expr()?,
        };
        match op {
            None => Ok(StmtKind::Let {
                name: self.plain_name(target)?,
                ty: None,
                value,
            }),
            Some(op) => Ok(StmtKind::Assign {
                target: self.place_target(target)?,
                op,
                value,
            }),
        }
    }

    /// `name: T = value` (§7.2), at the `:` after `target`, a plain name.
    fn typed_local(&mut self, target: Expr) -> PResult<StmtKind> {
        let name = self.plain_name(target)?;
        self.bump();
        let ty = self.ty(Some(&name.name))?;
        if self.eat(&TokenKind::Eq).is_none() {
            let hint = "a local needs a value: write `name: T = value`";
            return Err(self.expected_hint("`=` and the local's value", hint.to_string()));
        }
        let value = self.assigned()?;
        Ok(StmtKind::Let {
            name,
            ty: Some(ty),
            value,
        })
    }

    /// Whether `IDENT :` at token `i` starts a typed local, `name: T = value`, rather
    /// than a map entry or a struct field: an `=` follows on its line, outside any
    /// brackets, before a `,`, `;` or `}` (see the module docs).
    fn typed_local_at(&self, i: usize) -> bool {
        if self.tokens.get(i + 1).map(|t| &t.kind) != Some(&TokenKind::Colon) {
            return false;
        }
        // Each bracketed group is stepped over whole, so a literal nested N deep is not
        // walked once per level.
        let mut at = i + 2;
        loop {
            match &self.tokens[at].kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                    match self.closers[at] {
                        usize::MAX => return false,
                        closer => at = closer,
                    }
                }
                TokenKind::Eq => return true,
                TokenKind::Eof
                | TokenKind::RParen
                | TokenKind::RBracket
                | TokenKind::RBrace
                | TokenKind::Comma
                | TokenKind::Semi
                | TokenKind::Newline => return false,
                _ => {}
            }
            at += 1;
        }
    }

    /// `a, b := value` or `a, b = value` (§7.2, §7.3), at the `,` after the first
    /// target.
    fn destructure(&mut self, first: Expr) -> PResult<StmtKind> {
        let mut targets = vec![first];
        while self.eat(&TokenKind::Comma).is_some() {
            targets.push(self.expr()?);
        }
        let declares = match self.peek_kind() {
            TokenKind::ColonEq => true,
            TokenKind::Eq => false,
            _ => {
                let hint = "declare the names with `:=`, or assign them with `=`";
                return Err(self.expected_hint("`:=` or `=` after the names", hint.to_string()));
            }
        };
        self.bump();
        let value = self.assigned()?;
        if targets.iter().all(Expr::is_discard) {
            let span = Span::new(targets[0].span.start, targets[targets.len() - 1].span.end);
            self.diags.push(
                Diagnostic::error(span, "a destructuring of only _ keeps nothing")
                    .hint("drop every value with `_ = …`"),
            );
            return Err(Bail);
        }
        if declares {
            let names = targets
                .into_iter()
                .map(|target| self.plain_name(target))
                .collect::<PResult<_>>()?;
            Ok(StmtKind::LetMany { names, value })
        } else {
            let targets = targets
                .into_iter()
                .map(|target| self.place_target(target))
                .collect::<PResult<_>>()?;
            Ok(StmtKind::AssignMany { targets, value })
        }
    }

    /// The right side of a `:=`, `=` or `return`: a `$` command (§7.11), or an
    /// expression.
    fn assigned(&mut self) -> PResult<Expr> {
        if !matches!(self.peek_kind(), TokenKind::Shell(_)) {
            return self.expr();
        }
        let span = self.peek().span;
        Ok(Expr::new(ExprKind::Shell(self.str_lit()), span))
    }

    /// The name a `:=` declares, which must be a plain one.
    fn plain_name(&mut self, target: Expr) -> PResult<Ident> {
        match target.kind {
            ExprKind::Name(name) => Ok(Ident {
                name,
                span: target.span,
            }),
            _ => {
                self.diags.push(
                    Diagnostic::error(target.span, "`:=` declares a plain name")
                        .hint("assign into a field or index with `=`"),
                );
                Err(Bail)
            }
        }
    }

    /// The target of an `=`, `+=` or `-=`, which must be a place.
    fn place_target(&mut self, target: Expr) -> PResult<Expr> {
        if !is_place(&target) {
            self.diags.push(
                Diagnostic::error(target.span, "cannot assign to this expression").hint(
                    "assign to a local, or into its fields, keys and indexes: `s.field = v`, \
                     `m[\"k\"] = v`, `xs[i] = v`",
                ),
            );
            return Err(Bail);
        }
        Ok(target)
    }

    /// `if cond { } [else if … | else { }]`.
    fn if_stmt(&mut self) -> PResult<IfStmt> {
        let start = self.bump().start;
        let cond = self.expr()?;
        let then = self.block()?;
        let else_ = match self.at_else() {
            Follows::Else => {
                self.bump();
                if self.at_kw(Keyword::If) {
                    self.enter()?;
                    let nested = self.if_stmt();
                    self.leave();
                    Some(Else::If(Box::new(nested?)))
                } else {
                    Some(Else::Block(self.block()?))
                }
            }
            // Read as `else if`, its `elif` standing for the `if`, so the branch is
            // still checked.
            Follows::Elif => {
                self.enter()?;
                let nested = self.if_stmt();
                self.leave();
                Some(Else::If(Box::new(nested?)))
            }
            Follows::Nothing => None,
        };
        Ok(IfStmt {
            cond,
            then,
            else_,
            span: self.since(start),
        })
    }

    /// What follows an `if`'s block. An `else` on the next line is reported, and the
    /// line break stepped over so it still attaches (§7.4); so is an `elif` or `elsif`,
    /// on this line or the next, which reads as `else if`.
    fn at_else(&mut self) -> Follows {
        if self.at_kw(Keyword::Else) {
            return Follows::Else;
        }
        let next_line = self.at(&TokenKind::Newline);
        let after = usize::from(next_line);
        if next_line && self.nth(1) == &TokenKind::Kw(Keyword::Else) {
            let hint = if self.nth(2) == &TokenKind::Kw(Keyword::If) {
                "write `} else if … {`"
            } else {
                "write `} else {`"
            };
            self.bump();
            let span = self.peek().span;
            self.diags.push(
                Diagnostic::error(span, "`else` must follow `}` on the same line").hint(hint),
            );
            return Follows::Else;
        }
        let elif =
            matches!(self.nth(after), TokenKind::Ident(word) if word == "elif" || word == "elsif");
        if elif && self.at_condition(after + 1) {
            if next_line {
                self.bump();
            }
            let span = self.peek().span;
            self.foreign_keyword(
                span,
                "write `} else if … {` on the closing brace's line".to_string(),
            );
            return Follows::Elif;
        }
        Follows::Nothing
    }

    fn for_stmt(&mut self) -> PResult<ForStmt> {
        let start = self.peek().span.start;
        let head = self.for_head()?;
        let body = self.block()?;
        Ok(ForStmt {
            head,
            body,
            span: self.since(start),
        })
    }

    /// `parallel [(max=N)] { }` or `parallel [(max=N)] for …` (§7.7).
    fn parallel(&mut self) -> PResult<StmtKind> {
        self.bump();
        let max = match self.eat(&TokenKind::LParen) {
            Some(open) => match (self.peek_kind(), self.nth(1)) {
                (TokenKind::Ident(word), TokenKind::Eq) if word == "max" => {
                    self.bump();
                    self.bump();
                    let max = self.expr()?;
                    self.expect(&TokenKind::RParen, "`)`")?;
                    Some(max)
                }
                _ => {
                    self.skip_to_closer(&TokenKind::RParen);
                    self.diags.push(
                        Diagnostic::error(self.since(open.start), "`parallel` takes only `max=N`")
                            .hint("`parallel(max=2) { ... }` runs at most two branches at once"),
                    );
                    None
                }
            },
            None => None,
        };
        let body = if self.at_kw(Keyword::For) {
            ParallelBody::For(Box::new(self.for_stmt()?))
        } else {
            ParallelBody::Block(self.block()?)
        };
        Ok(StmtKind::Parallel { max, body })
    }

    // --- Other languages' habits ----------------------------------------------------

    /// Reports the word at `span`, another language's keyword, with `hint` writing its
    /// v2 form.
    fn foreign_keyword(&mut self, span: Span, hint: String) {
        let word = &self.src[span.start..span.end];
        self.diags
            .push(Diagnostic::error(span, format!("`{word}` is not a keyword")).hint(hint));
    }

    /// Whether the `n`th token from here starts a condition, so the word before it is
    /// another language's keyword rather than a name: a value that cannot go on an
    /// expression after a name, or a parenthesized one with a `{` after it.
    fn at_condition(&self, n: usize) -> bool {
        match self.nth(n) {
            TokenKind::Ident(_)
            | TokenKind::Int(_)
            | TokenKind::Float(_)
            | TokenKind::Duration { .. }
            | TokenKind::Str(_)
            | TokenKind::Fenced(_)
            | TokenKind::Kw(Keyword::True | Keyword::False | Keyword::Nil | Keyword::SelfKw)
            | TokenKind::Bang => true,
            TokenKind::LParen => self.after_brackets(self.index(n)) == Some(&TokenKind::LBrace),
            _ => false,
        }
    }

    /// `let x = v`, `var x = v` or `const x = v` in a block, at the keyword: reported,
    /// and read as the local `x := v` when it has that shape and ends its line, so the
    /// local's uses still resolve. Any other shape is skipped. The hint names the local
    /// only when `=` or `:=` follows the name, and quotes the value only when it parsed
    /// cleanly to the end of its line.
    fn foreign_local(&mut self) -> PResult<StmtKind> {
        let keyword = self.bump();
        let local = match (self.peek_kind(), self.nth(1)) {
            (TokenKind::Ident(name), TokenKind::Eq | TokenKind::ColonEq) => {
                Some(Case::Lower.fix(name).unwrap_or_else(|| name.clone()))
            }
            _ => None,
        };
        let mark = self.diags.len();
        let stmt = match self.expr_stmt() {
            Ok(stmt @ StmtKind::Let { .. }) => Some(stmt),
            Ok(StmtKind::Assign {
                target:
                    Expr {
                        kind: ExprKind::Name(name),
                        span,
                        ..
                    },
                op: AssignOp::Set,
                value,
            }) => Some(StmtKind::Let {
                name: Ident { name, span },
                ty: None,
                value,
            }),
            _ => None,
        };
        let ends = self.at_terminator();
        let value = match &stmt {
            Some(StmtKind::Let { value, .. }) if ends && self.diags.len() == mark => {
                snippet(&self.src[value.span.start..value.span.end])
            }
            _ => "…".to_string(),
        };
        let fix = match local {
            Some(local) => format!("{local} := {value}"),
            None => "name := value".to_string(),
        };
        self.foreign_keyword(
            keyword,
            format!("a local is declared with `:=`: write `{fix}`"),
        );
        stmt.filter(|_| ends).ok_or(Bail)
    }

    /// `let X = v`, `var X = v` or `const X = v` at the top level, at the keyword:
    /// reported with the constant it means, and dropped. The value is read only to
    /// quote it back, when it parses cleanly to the end of its line; then the parser
    /// steps back to the `=`.
    fn foreign_constant(&mut self) -> Bail {
        let keyword = self.bump();
        let TokenKind::Ident(name) = self.bump_token().kind else {
            unreachable!("the caller saw a name after the keyword");
        };
        let constant = Case::Upper.fix(&name).unwrap_or(name);
        let mut value = "…".to_string();
        if matches!(self.peek_kind(), TokenKind::Eq | TokenKind::ColonEq) {
            let (pos, last_end, too_deep, diags) =
                (self.pos, self.last_end, self.too_deep, self.diags.len());
            self.bump();
            if let Ok(expr) = self.expr() {
                if self.diags.len() == diags && self.at_terminator() {
                    value = snippet(&self.src[expr.span.start..expr.span.end]);
                }
            }
            (self.pos, self.last_end, self.too_deep) = (pos, last_end, too_deep);
            self.diags.truncate(diags);
        }
        self.foreign_keyword(
            keyword,
            format!("a constant is declared with `::`: write `{constant} :: {value}`"),
        );
        Bail
    }

    /// A `for` at the top level, at the keyword: a `for` loops only in a proc's or a
    /// slot's block (§4). The caller's resync drops it with its braced body.
    fn top_level_for(&mut self) -> Bail {
        let span = self.peek().span;
        self.diags.push(
            Diagnostic::error(span, "a `for` runs only inside a proc or a slot").hint(
                "write each definition out, and put the part they repeat in a proc they call",
            ),
        );
        Bail
    }

    /// `fn name`, `def name`, `function name` or `func name` at the top level, at the
    /// keyword: reported with the proc it means, and dropped with its braced body. A
    /// body without braces, Python's indented one, is not stepped over, so its lines
    /// report as they parse.
    fn foreign_proc(&mut self) -> Bail {
        let keyword = self.peek().span;
        let TokenKind::Ident(name) = self.nth(1) else {
            unreachable!("the caller saw a name after the keyword");
        };
        let proc = Case::Lower.fix(name).unwrap_or_else(|| name.clone());
        self.foreign_keyword(
            keyword,
            format!("a proc is declared with `::`: write `{proc} :: proc(…) {{ … }}`"),
        );
        Bail
    }

    // --- Expressions --------------------------------------------------------------

    fn expr(&mut self) -> PResult<Expr> {
        self.enter()?;
        let expr = self.send();
        self.leave();
        expr
    }

    /// `agent <- prompt`, the loosest level; the prompt is a whole expression.
    fn send(&mut self) -> PResult<Expr> {
        let agent = self.binary(1)?;
        if self.eat(&TokenKind::LArrow).is_none() {
            return Ok(agent);
        }
        let prompt = self.expr()?;
        let span = Span::new(agent.span.start, prompt.span.end);
        Ok(Expr::new(
            ExprKind::Send {
                agent: Box::new(agent),
                prompt: Box::new(prompt),
            },
            span,
        ))
    }

    /// The binary levels from `min` up, by precedence climbing; each level folds
    /// left, and a second comparison in a row is reported.
    fn binary(&mut self, min: u8) -> PResult<Expr> {
        let mut lhs = self.unary()?;
        let mut folds = 0;
        let result = loop {
            let Some((op, prec)) = binary_op(self.peek_kind()) else {
                break Ok(lhs);
            };
            if prec < min {
                break Ok(lhs);
            }
            if let Err(bail) = self.enter() {
                break Err(bail);
            }
            folds += 1;
            let op_span = self.bump();
            let rhs = match self.binary(prec + 1) {
                Ok(rhs) => rhs,
                Err(bail) => break Err(bail),
            };
            lhs = fold(lhs, op, op_span, rhs);
            if prec != COMPARISON || !matches!(binary_op(self.peek_kind()), Some((_, COMPARISON))) {
                continue;
            }
            // `a < b < c`: fold the rest of the chain, then report it once.
            while let Some((op, COMPARISON)) = binary_op(self.peek_kind()) {
                if let Err(bail) = self.enter() {
                    self.depth -= folds;
                    return Err(bail);
                }
                folds += 1;
                let op_span = self.bump();
                let rhs = match self.binary(COMPARISON + 1) {
                    Ok(rhs) => rhs,
                    Err(bail) => {
                        self.depth -= folds;
                        return Err(bail);
                    }
                };
                lhs = fold(lhs, op, op_span, rhs);
            }
            self.diags.push(
                Diagnostic::error(lhs.span, "comparisons do not chain")
                    .hint("join them with `&&`: `a < b && b < c`"),
            );
        };
        self.depth -= folds;
        result
    }

    /// `-x` and `!x`.
    fn unary(&mut self) -> PResult<Expr> {
        let op = match self.peek_kind() {
            TokenKind::Minus => UnaryOp::Neg,
            TokenKind::Bang => UnaryOp::Not,
            _ => return self.postfix(),
        };
        let start = self.bump().start;
        self.enter()?;
        let operand = self.unary();
        self.leave();
        let operand = operand?;
        let span = Span::new(start, operand.span.end);
        Ok(Expr::new(
            ExprKind::Unary {
                op,
                operand: Box::new(operand),
            },
            span,
        ))
    }

    /// A primary followed by any run of `.name`, `.N`, `[index]` and `(args)`.
    fn postfix(&mut self) -> PResult<Expr> {
        let mut expr = self.primary()?;
        let mut folds = 0;
        let result = loop {
            let literal = self.at(&TokenKind::LBrace) && self.at_struct_lit(&expr);
            if !literal
                && !matches!(
                    self.peek_kind(),
                    TokenKind::Dot | TokenKind::LBracket | TokenKind::LParen
                )
            {
                break Ok(expr);
            }
            if let Err(bail) = self.enter() {
                break Err(bail);
            }
            folds += 1;
            let start = expr.span.start;
            let token = self.bump_token();
            let kind = match token.kind {
                TokenKind::Dot => {
                    let member = match self.peek_kind() {
                        TokenKind::Ident(name) => {
                            let name = name.clone();
                            Member::Name(Ident {
                                name,
                                span: self.bump(),
                            })
                        }
                        &TokenKind::Int(index) => Member::Copy {
                            index,
                            span: self.bump(),
                        },
                        _ => break Err(self.expected("a field name after `.`")),
                    };
                    ExprKind::Field {
                        base: Box::new(expr),
                        member,
                    }
                }
                TokenKind::LBracket => ExprKind::Index {
                    base: Box::new(expr),
                    index: Box::new(self.bracketed(token.span, &TokenKind::RBracket, "[", "]")),
                },
                TokenKind::LBrace => {
                    let name = Box::new(into_qname(expr).expect("a struct literal follows a name"));
                    self.map_depth += 1;
                    let fields = self.comma_list(token.span, Noun::Fields, Self::field_init);
                    self.map_depth -= 1;
                    ExprKind::StructLit { name, fields }
                }
                _ => ExprKind::Call {
                    callee: Box::new(expr),
                    args: self.comma_list(token.span, Noun::Args, Self::arg),
                },
            };
            expr = Expr::new(kind, self.since(start));
        };
        self.depth -= folds;
        result
    }

    /// Whether the `{` here, after `expr`, opens a struct literal (see the module docs).
    fn at_struct_lit(&self, expr: &Expr) -> bool {
        if qname_len(expr).is_none() {
            return false;
        }
        let at = self.index(0);
        let brace = self.tokens[at].span;
        if self.src[expr.span.end..brace.start].contains('\n') {
            return false;
        }
        self.struct_lit_at(at, expr.span.end)
    }

    /// Whether the `{` at token `brace`, on the line of a name ending at `name_end`,
    /// opens a struct literal by what follows it: `IDENT :` that is not a typed local,
    /// or a `}` when the `{` touches the name.
    fn struct_lit_at(&self, brace: usize, name_end: usize) -> bool {
        let mut i = brace + 1;
        while self.tokens[i].kind == TokenKind::Newline {
            i += 1;
        }
        match (
            &self.tokens[i].kind,
            self.tokens.get(i + 1).map(|t| &t.kind),
        ) {
            (TokenKind::Ident(_), Some(TokenKind::Colon)) => !self.typed_local_at(i),
            (TokenKind::RBrace, _) => self.tokens[brace].span.start == name_end,
            _ => false,
        }
    }

    /// `field: value` in a struct literal. A `:` or value that fails to parse is skipped
    /// and an `Error` value stands in, so the field keeps its place and the literal is
    /// not also missing it.
    fn field_init(&mut self) -> PResult<FieldInit> {
        let name = self.ident("a field name")?;
        let value = self.item_part(
            &TokenKind::RBrace,
            |p| {
                p.expect(&TokenKind::Colon, "`:` after the field name")?;
                p.expr()
            },
            |span| Expr::new(ExprKind::Error, span),
        )?;
        Ok(FieldInit {
            span: self.since(name.span.start),
            name,
            value,
            trivia: Trivia::NONE,
        })
    }

    fn primary(&mut self) -> PResult<Expr> {
        if let Some(fraction) = self.bare_fraction() {
            return Ok(fraction);
        }
        let token = self.peek();
        let span = token.span;
        let kind = match &token.kind {
            &TokenKind::Int(value) => ExprKind::Int(value),
            &TokenKind::Float(value) => ExprKind::Float(value),
            &TokenKind::Duration { value, unit } => ExprKind::Duration { value, unit },
            TokenKind::Kw(Keyword::True) => ExprKind::Bool(true),
            TokenKind::Kw(Keyword::False) => ExprKind::Bool(false),
            TokenKind::Kw(Keyword::Nil) => ExprKind::Nil,
            TokenKind::Kw(Keyword::SelfKw) => ExprKind::SelfRef,
            TokenKind::Ident(name) => ExprKind::Name(name.clone()),
            // `.member`, the name touching the dot; `. 5` is no operand.
            TokenKind::Dot if self.tokens[self.index(1)].span.start == span.end => {
                let dot = self.bump();
                let TokenKind::Ident(name) = self.peek_kind() else {
                    return Err(self.expected("a member name after `.`"));
                };
                let ident = Ident {
                    name: name.clone(),
                    span: self.bump(),
                };
                return Ok(Expr::new(ExprKind::EnumValue(ident), self.since(dot.start)));
            }
            TokenKind::Invalid => ExprKind::Error,
            TokenKind::Str(_) | TokenKind::Fenced(_) => {
                return Ok(Expr::new(ExprKind::Str(self.str_lit()), span));
            }
            TokenKind::LBracket => {
                let open = self.bump();
                let kind = match self.literal_items(open, Noun::List, Self::expr) {
                    Some(items) => ExprKind::List(items),
                    None => ExprKind::Error,
                };
                return Ok(Expr::new(kind, self.since(open.start)));
            }
            TokenKind::LBrace => {
                let open = self.bump();
                self.map_depth += 1;
                let entries = self.literal_items(open, Noun::Map, Self::map_entry);
                self.map_depth -= 1;
                let kind = match entries {
                    Some(entries) => ExprKind::Map(entries),
                    None => ExprKind::Error,
                };
                return Ok(Expr::new(kind, self.since(open.start)));
            }
            TokenKind::LParen => {
                let open = self.bump();
                let inner = self.bracketed(open, &TokenKind::RParen, "(", ")");
                return Ok(Expr::new(
                    ExprKind::Paren(Box::new(inner)),
                    self.since(open.start),
                ));
            }
            TokenKind::Shell(_) => {
                return Err(self.expected_hint("an expression", DOLLAR_HINT.to_string()));
            }
            _ => return Err(self.expected("an expression")),
        };
        self.bump();
        Ok(Expr::new(kind, span))
    }

    /// `.5` where an operand starts: a float missing its whole part, reported and
    /// consumed as one operand. Elsewhere `.` then a number is a copy index (`svc.0`),
    /// so only here can the parser tell.
    fn bare_fraction(&mut self) -> Option<Expr> {
        let dot = self.peek().span;
        let number = &self.tokens[self.index(1)];
        let glued = *self.peek_kind() == TokenKind::Dot
            && matches!(number.kind, TokenKind::Int(_) | TokenKind::Float(_))
            && number.span.start == dot.end;
        if !glued {
            return None;
        }
        let span = Span::new(dot.start, number.span.end);
        let literal = &self.src[span.start..span.end];
        self.diags.push(
            Diagnostic::error(span, format!("invalid number `{literal}`"))
                .hint(format!("write `0{literal}`")),
        );
        self.bump();
        self.bump();
        Some(Expr::new(ExprKind::Error, span))
    }

    /// The expression inside `( )` or `[ ]` whose opener (at `open`) is consumed,
    /// and its closer. On an error it skips to the closer and stands in an `Error`.
    fn bracketed(&mut self, open: Span, close: &TokenKind, opener: &str, closer: &str) -> Expr {
        let start = self.peek().span.start;
        match self.expr() {
            Ok(expr) => {
                if self.eat(close).is_none() {
                    if matches!(self.peek_kind(), TokenKind::RBrace | TokenKind::Eof) {
                        self.unclosed(open, opener, closer);
                    } else {
                        self.expected(&format!("`{closer}`"));
                        self.skip_to_closer(close);
                    }
                }
                expr
            }
            Err(Bail) => {
                self.skip_to_closer(close);
                Expr::new(ExprKind::Error, self.since(start))
            }
        }
    }

    /// [`comma_items`](Self::comma_items), its items' room cut to their count: a
    /// literal's first push reserves room for four, so a one-entry map nested 100 deep
    /// would hold four entries' room at each level.
    fn comma_list<T>(
        &mut self,
        open: Span,
        noun: Noun,
        item: impl FnMut(&mut Self) -> PResult<T>,
    ) -> Vec<T> {
        let (mut items, _) = self.comma_items(open, noun, item);
        items.shrink_to_fit();
        items
    }

    /// The items of a list or map literal, as [`comma_list`](Self::comma_list) reads
    /// them, or `None` where the literal broke: its error is already reported, and the
    /// checker must not judge what is left as a well-formed literal.
    fn literal_items<T>(
        &mut self,
        open: Span,
        noun: Noun,
        item: impl FnMut(&mut Self) -> PResult<T>,
    ) -> Option<Vec<T>> {
        let (mut items, whole) = self.comma_items(open, noun, item);
        items.shrink_to_fit();
        whole.then_some(items)
    }

    /// The items of a list, map, argument list or parameter list whose opener (at
    /// `open`) is consumed, through its closer, enforcing the §2.6 comma rules, and
    /// whether the list is whole. An item that fails to parse is skipped to its `,` and
    /// the list reads on; the list is whole only when it reaches its closer with every
    /// item read. A list one of whose items ran into a `$` line is not held to the
    /// trailing-comma rule, as that line took its `,`.
    fn comma_items<T>(
        &mut self,
        open: Span,
        noun: Noun,
        mut item: impl FnMut(&mut Self) -> PResult<T>,
    ) -> (Vec<T>, bool) {
        let close = noun.close();
        let mut items = Vec::new();
        let mut whole = true;
        // The opener, items, commas and closer, for telling whether the list spans
        // lines.
        let mut pieces = Pieces::new(open);
        let mut trailing = None;
        // An item ran into a `$` line, already reported where no value goes, which took
        // the rest of its line and the `,` that would end it.
        let mut shell = false;
        loop {
            match self.peek_kind() {
                kind if *kind == close => {
                    let closer = self.bump();
                    pieces.push(self.src, Piece::token(closer));
                    break;
                }
                TokenKind::RBrace | TokenKind::Eof | TokenKind::Newline => {
                    self.unclosed(open, noun.open(), noun.close_str());
                    return (items, false);
                }
                TokenKind::RParen | TokenKind::RBracket => {
                    let token = self.bump_token();
                    self.unmatched(&token);
                    continue;
                }
                _ => {}
            }
            let start = self.peek().span.start;
            match item(self) {
                Ok(value) => {
                    // Room for one first, which most literals hold.
                    if items.capacity() == 0 {
                        items.reserve_exact(1);
                    }
                    items.push(value);
                    shell |= self.tokens[..self.pos]
                        .iter()
                        .rfind(|token| token.kind != TokenKind::Newline)
                        .is_some_and(|token| matches!(token.kind, TokenKind::Shell(_)));
                    pieces.push(
                        self.src,
                        Piece {
                            span: self.since(start),
                            fenced: matches!(self.tokens[self.pos - 1].kind, TokenKind::Fenced(_)),
                        },
                    );
                }
                Err(Bail) => {
                    whole = false;
                    self.skip_to_item_end(&close);
                    if self.eat(&TokenKind::Comma).is_some() {
                        continue;
                    }
                    self.eat(&close);
                    return (items, false);
                }
            }
            trailing = None;
            let next = self.peek();
            if next.kind == TokenKind::Comma {
                let comma = self.bump();
                pieces.push(self.src, Piece::token(comma));
                trailing = Some(comma);
            } else if next.kind == close
                || matches!(
                    next.kind,
                    TokenKind::RParen
                        | TokenKind::RBracket
                        | TokenKind::RBrace
                        | TokenKind::Newline
                        | TokenKind::Eof
                )
            {
                // The closer, or a stray one, is handled at the top of the loop.
            } else if noun.starts_item(&next.kind) {
                let span = next.span;
                self.diags.push(
                    Diagnostic::error(span, format!("missing `,` between {}", noun.items()))
                        .hint(format!("separate {} with `,`", noun.items())),
                );
            } else {
                let what = format!("`,` or `{}`", noun.close_str());
                self.expected(&what);
                self.skip_to_closer(&close);
                return (items, false);
            }
        }
        if whole && !shell && !items.is_empty() {
            self.check_trailing_comma(noun, &pieces, trailing);
        }
        (items, whole)
    }

    /// The §2.6 trailing-comma rule over a closed, non-empty list's pieces.
    fn check_trailing_comma(&mut self, noun: Noun, pieces: &Pieces, trailing: Option<Span>) {
        let (whole, a_whole) = (noun.whole(), noun.a_whole());
        match (pieces.spans_lines, trailing) {
            (true, None) => {
                // The piece before the closer is the last item.
                let end = pieces.before;
                self.diags.push(
                    Diagnostic::error(
                        Span::new(end, end),
                        format!("missing trailing `,` in a multi-line {whole}"),
                    )
                    .hint(format!(
                        "{a_whole} spanning lines ends every item with `,`, the last one included"
                    )),
                );
            }
            (false, Some(comma)) => self.diags.push(
                Diagnostic::error(comma, format!("trailing `,` in a one-line {whole}")).hint(
                    format!("drop it; only {a_whole} spanning lines ends in `,`"),
                ),
            ),
            _ => {}
        }
    }

    /// `value` or `name=value`. A value that fails to parse is skipped and an `Error`
    /// stands in, so the argument keeps its place and the call is not also missing it.
    fn arg(&mut self) -> PResult<Arg> {
        let start = self.peek().span.start;
        let name = match (self.peek_kind(), self.nth(1)) {
            (TokenKind::Ident(_), TokenKind::Eq) => {
                let name = self.ident("an argument name")?;
                self.bump();
                Some(name)
            }
            _ => None,
        };
        let value = self.item_expr(&TokenKind::RParen)?;
        Ok(Arg {
            name,
            value,
            span: self.since(start),
            trivia: Trivia::NONE,
        })
    }

    /// `key: value`, where the key is an identifier or a plain string.
    fn map_entry(&mut self) -> PResult<MapEntry> {
        let key = match self.peek_kind() {
            TokenKind::Ident(name) => {
                let name = name.clone();
                MapKey {
                    name,
                    quoted: false,
                    span: self.bump(),
                }
            }
            TokenKind::Str(_) => {
                let lit = self.str_lit();
                let name = lit.plain().unwrap_or_else(|| {
                    self.diags.push(
                        Diagnostic::error(lit.span, "a map key cannot interpolate")
                            .hint("keys are literal; set a computed key with `m[key] = value`"),
                    );
                    lit.parts
                        .iter()
                        .filter_map(|part| match part {
                            StrPart::Text(text) => Some(text.as_str()),
                            StrPart::Interp(_) => None,
                        })
                        .collect()
                });
                MapKey {
                    name,
                    quoted: true,
                    span: lit.span,
                }
            }
            _ => return Err(self.expected("a map key")),
        };
        self.expect(&TokenKind::Colon, "`:` after the map key")?;
        let value = self.expr()?;
        Ok(MapEntry {
            span: self.since(key.span.start),
            key,
            value,
            trivia: Trivia::NONE,
        })
    }

    /// The string-like token here, its interpolations parsed.
    fn str_lit(&mut self) -> StrLit {
        let token = self.bump_token();
        let (kind, segments) = match token.kind {
            TokenKind::Str(segments) => (StrKind::Quoted, segments),
            TokenKind::Fenced(segments) => (StrKind::Fenced, segments),
            TokenKind::Shell(segments) => (StrKind::Shell, segments),
            other => unreachable!("str_lit at {other:?}"),
        };
        let mut parts = Vec::with_capacity(segments.len());
        for segment in segments {
            parts.push(match segment {
                Segment::Text(text) => StrPart::Text(text),
                Segment::Interp(interp) => StrPart::Interp(self.interp(interp)),
            });
        }
        StrLit {
            kind,
            parts,
            span: token.span,
        }
    }

    /// One `#{…}`: exactly one expression, parsed over the lexer's nested tokens. An
    /// unterminated one is the lexer's error alone.
    fn interp(&mut self, interp: Interp) -> Expr {
        let error = Expr::new(ExprKind::Error, interp.span);
        if self.broken.iter().any(|b| b.start == interp.span.start) {
            return error;
        }
        let end = interp.span.end;
        let mut tokens = interp.tokens;
        // The closing `}` stands in as the end.
        tokens.push(Token {
            kind: TokenKind::Eof,
            span: Span::new(end - 1, end),
        });
        let mut inner = Parser::new(self.src, tokens, self.broken, self.depth, true);
        inner.too_deep = self.too_deep;
        let expr = if inner.at(&TokenKind::Eof) {
            inner.diags.push(
                Diagnostic::error(interp.span, "empty interpolation")
                    .hint("put the value to insert between the braces: `#{name}`"),
            );
            error
        } else {
            match inner.expr() {
                Ok(expr) => {
                    if !inner.at(&TokenKind::Eof) {
                        inner.unexpected(|span, found| {
                            Diagnostic::error(span, format!("unexpected {found} in interpolation"))
                                .hint("an interpolation holds one expression")
                        });
                    }
                    expr
                }
                Err(Bail) => error,
            }
        };
        self.diags.append(&mut inner.diags);
        self.too_deep = inner.too_deep;
        expr
    }
}

/// The comparison level, whose operators never chain.
const COMPARISON: u8 = 3;

/// A binary operator and its level, loosest first (§6.1): `||` 1, `&&` 2,
/// comparisons 3, `??` 4, `+ -` 5, `* /` 6.
fn binary_op(kind: &TokenKind) -> Option<(BinaryOp, u8)> {
    Some(match kind {
        TokenKind::OrOr => (BinaryOp::Or, 1),
        TokenKind::AndAnd => (BinaryOp::And, 2),
        TokenKind::EqEq => (BinaryOp::Eq, COMPARISON),
        TokenKind::BangEq => (BinaryOp::Ne, COMPARISON),
        TokenKind::Lt => (BinaryOp::Lt, COMPARISON),
        TokenKind::Le => (BinaryOp::Le, COMPARISON),
        TokenKind::Gt => (BinaryOp::Gt, COMPARISON),
        TokenKind::Ge => (BinaryOp::Ge, COMPARISON),
        TokenKind::Kw(Keyword::In) => (BinaryOp::In, COMPARISON),
        TokenKind::QuestionQuestion => (BinaryOp::Coalesce, 4),
        TokenKind::Plus => (BinaryOp::Add, 5),
        TokenKind::Minus => (BinaryOp::Sub, 5),
        TokenKind::Star => (BinaryOp::Mul, 6),
        TokenKind::Slash => (BinaryOp::Div, 6),
        _ => return None,
    })
}

/// The `Error` type standing in over `span` for a type that failed to parse.
fn error_type(span: Span) -> Type {
    Type {
        kind: TypeKind::Error,
        span,
    }
}

fn fold(lhs: Expr, op: BinaryOp, op_span: Span, rhs: Expr) -> Expr {
    let span = Span::new(lhs.span.start, rhs.span.end);
    Expr::new(
        ExprKind::Binary {
            op,
            op_span,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        },
        span,
    )
}

/// The enum declaration a set of strings written as a type stands for, named after
/// the parameter, field or proc that `owner` names: `Target :: enum { staging,
/// production }`. Each plain string becomes a `lower_snake` member; one that
/// interpolates or spells no name is left out.
fn enum_for(owner: Option<&str>, strings: &[StrLit]) -> String {
    let name = owner
        .and_then(|owner| Case::Ada.fix(owner))
        .unwrap_or_else(|| "Name".to_string());
    let mut members: Vec<String> = Vec::new();
    for text in strings.iter().filter_map(StrLit::plain) {
        let word: String = text
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        if let Some(member) = Case::Lower.fix(&word) {
            if !members.contains(&member) {
                members.push(member);
            }
        }
    }
    let members = if members.is_empty() {
        "…".to_string()
    } else {
        members.join(", ")
    };
    format!("{name} :: enum {{ {members} }}")
}

/// Whether `kind` can start an expression.
fn starts_expr(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Ident(_)
            | TokenKind::Int(_)
            | TokenKind::Float(_)
            | TokenKind::Duration { .. }
            | TokenKind::Str(_)
            | TokenKind::Fenced(_)
            | TokenKind::Kw(Keyword::True | Keyword::False | Keyword::Nil | Keyword::SelfKw)
            | TokenKind::LBracket
            | TokenKind::LBrace
            | TokenKind::LParen
            | TokenKind::Minus
            | TokenKind::Bang
            | TokenKind::Dot
    )
}

/// Whether `kind`, right after a key, starts that key's value rather than
/// continuing a statement: what makes `key { IDENT … }` a nested body.
fn starts_value(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Ident(_)
            | TokenKind::Int(_)
            | TokenKind::Float(_)
            | TokenKind::Duration { .. }
            | TokenKind::Str(_)
            | TokenKind::Fenced(_)
            | TokenKind::Kw(Keyword::True | Keyword::False | Keyword::Nil)
            | TokenKind::LBrace
            | TokenKind::Minus
            | TokenKind::Bang
    )
}

/// Whether `kind`, after `IDENT [ … ]`, continues a statement through that index: a
/// call, field, further index, send or assignment.
fn continues_statement(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::LParen
            | TokenKind::Dot
            | TokenKind::LBracket
            | TokenKind::LArrow
            | TokenKind::Eq
            | TokenKind::PlusEq
            | TokenKind::MinusEq
            | TokenKind::ColonEq
    )
}

/// What the file goes on with after a `package` line whose name ends at `end`, trimmed,
/// with its span: the rest of that line after a `;`, unless it is empty or a comment,
/// else the next line that is not blank; `None` if only blank lines follow. Anything
/// else on the line is part of it, and goes with it.
fn after_package_line(src: &str, end: usize) -> Option<(Span, &str)> {
    fn trimmed(start: usize, text: &str) -> (Span, &str) {
        let start = start + (text.len() - text.trim_start().len());
        let text = text.trim();
        (Span::new(start, start + text.len()), text)
    }
    let line_end = |start: usize| src[start..].find('\n').map_or(src.len(), |i| start + i);
    let mut next = line_end(end);
    let (span, rest) = trimmed(end, &src[end..next]);
    if let Some(tail) = rest.strip_prefix(';') {
        let (span, tail) = trimmed(span.start + 1, tail);
        if !tail.is_empty() && !tail.starts_with("//") && !tail.starts_with("/*") {
            return Some((span, tail));
        }
    }
    while next < src.len() {
        let start = next + 1;
        next = line_end(start);
        let (span, text) = trimmed(start, &src[start..next]);
        if !text.is_empty() {
            return Some((span, text));
        }
    }
    None
}

/// [`Parser::closers`] for `tokens`.
fn closers(tokens: &[Token]) -> Vec<usize> {
    let mut closers = vec![usize::MAX; tokens.len()];
    let mut open = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => open.push(i),
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                if let Some(opener) = open.pop() {
                    closers[opener] = i;
                }
            }
            _ => {}
        }
    }
    closers
}

/// How many segments `expr` has as a struct's name, when it is a name or a dotted name,
/// which a struct literal may follow.
fn qname_len(expr: &Expr) -> Option<usize> {
    let (mut len, mut at) = (1, expr);
    loop {
        match &at.kind {
            ExprKind::Name(_) => return Some(len),
            ExprKind::Field {
                base,
                member: Member::Name(_),
            } => {
                len += 1;
                at = base;
            }
            _ => return None,
        }
    }
}

/// `expr` as a struct's name, when it is a name or a dotted name: `Repo`, `shared.Repo`.
fn into_qname(expr: Expr) -> Option<QName> {
    let span = expr.span;
    let (mut segments, mut at) = (Vec::with_capacity(qname_len(&expr)?), expr);
    loop {
        match at.kind {
            ExprKind::Name(name) => {
                segments.push(Ident {
                    name,
                    span: at.span,
                });
                break;
            }
            ExprKind::Field {
                base,
                member: Member::Name(name),
            } => {
                segments.push(name);
                at = *base;
            }
            _ => return None,
        }
    }
    segments.reverse();
    Some(QName { segments, span })
}

/// Whether `expr` can be assigned to: a name, then any fields and indexes (§7.3).
fn is_place(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Name(_) => true,
        ExprKind::Field {
            base,
            member: Member::Name(_),
        }
        | ExprKind::Index { base, .. } => is_place(base),
        _ => false,
    }
}

/// The hint for a lowercase word that names a built-in type, for the error that reports
/// it (§5.1): its `core.` spelling, or for an agent or a reply, its kind's.
fn lowercase_builtin(word: &str) -> Option<String> {
    let core = match word {
        "agent" | "reply" => {
            let (what, suffix) = match word {
                "agent" => ("an agent", "Agent"),
                _ => ("a reply", "Reply"),
            };
            return Some(format!(
                "{what}'s type names its kind: write `claude.{suffix}`, `codex.{suffix}` or a \
                 plugin's `<leaf>.{suffix}`"
            ));
        }
        "sandbox" => "core.Sandbox",
        "queue" => "core.Queue",
        "service" => "core.Service",
        "scope" => "core.Scope",
        _ => return None,
    };
    Some(format!("built-in types live in core: write `{core}`"))
}
