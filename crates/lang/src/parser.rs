//! The v2 parser (reference §2-§6, §12). [`parse`] lexes one file and
//! parses it into a [`File`], reporting every syntax error rather than stopping at the
//! first (§16.2): on an error it skips to the next terminator or closing brace, and the
//! nodes around the error are still built, with [`ExprKind::Error`] where a value could
//! not be read, so nothing cascades. The decisions the spec leaves to the parser are
//! pinned by its tests.

use crate::agent::AgentDecl;
use crate::ast::{
    self, agent_callee, AliasDecl, Arg, AssignOp, BinaryOp, Block, Body, Daemon, Decl, DeclValue,
    DefKind, Definition, Else, EnumDecl, EnumMember, Expr, ExprKind, FieldDecl, FieldInit, File,
    ForHead, ForIter, ForStmt, Ident, IfStmt, Import, ImportKind, Item, JailedExpr, LetName,
    MapEntry, MapKey, MatchArm, MatchStmt, Member, MemberValue, ParallelBody, ParallelExpr, Param,
    Pattern, PatternKind, PatternPlace, PlaceKind, Proc, ProcType, QName, Setting, SettingValue,
    ShellLine, Slot, SlotParam, Stmt, StmtKind, StrKind, StrLit, StrPart, StructBody, StructDecl,
    Test, Trivia, Type, TypeKind, TypeParam, UnaryOp, WithExpr,
};
use crate::collection;
use crate::diag::{Diagnostic, Severity, Span};
use crate::dollar::{self, Quote};
use crate::lexer::{gap_lines, lex, Interp, Keyword, Segment, Token, TokenKind, DOLLAR_HINT};
use crate::naming::{is_type_cased, Case};
use crate::suggest::{shortened, snippet, struct_literal_hint, BODY_AT_TOP_LEVEL};
use crate::trivia;

/// How deep brackets, blocks, bodies, operator chains and interpolations may nest, and a
/// constant's value and type. A tree this deep takes about 4 MiB of stack to load in a
/// debug build and under 1 MiB optimized: inside [`LOAD_STACK`].
pub const MAX_DEPTH: usize = 256;

/// The stack a thread that loads a config gets: a tree nested [`MAX_DEPTH`] deep needs
/// more than a default 2 MiB thread has in a debug build.
pub const LOAD_STACK: usize = 8 << 20;

/// The primitive types (§5.1): the words a bare type names, and what each parses to.
pub const PRIMITIVE_TYPES: [(&str, TypeKind); 5] = [
    ("int", TypeKind::Int),
    ("float", TypeKind::Float),
    ("bool", TypeKind::Bool),
    ("str", TypeKind::String),
    ("duration", TypeKind::Duration),
];

/// A word that is no type but that the parser recognises as meaning `str` (§5.1): written as
/// a type, it is an unknown type whose hint writes `str`, and the type is read as `str`.
/// Anywhere else it is an ordinary name, free for a local or a field.
pub const RETIRED_STR: &str = "string";

/// The type that takes an item type in brackets (§5.1), `list[str]`.
pub const LIST_TYPE: &str = "list";

/// The type that takes a key type and a value type in brackets (§5.1), `map[str, int]`.
pub const MAP_TYPE: &str = "map";

/// The type that takes a value type and an error type in brackets (§5.4),
/// `result[str, fs.Error]`.
pub const RESULT_TYPE: &str = "result";

/// The capitalised words the parser recognises as meaning a container type (§5.1), each with
/// that type's word: written as a type, each is an unknown type whose hint writes the word,
/// and the type is read as the word's. Anywhere else each is a name a declared type cannot
/// take.
pub const RETIRED_ITEM_TYPES: [(&str, &str); 2] = [("List", "list"), ("Map", "map")];

/// The capitalised word the parser recognises as meaning [`RESULT_TYPE`] (§5.4), read as it
/// where a type is written, as [`RETIRED_ITEM_TYPES`] are.
pub const RETIRED_RESULT: &str = "Result";

/// The word that starts a match statement (§7.12): reserved, but lexed as a name, so it
/// still keys a setting and names a member after a dot.
pub const MATCH: &str = "match";

/// What a match arm starts with (§7.12), as an error that finds something else names it.
const PATTERN: &str = "a pattern: Member, Member(…) or _";

/// What a `mut` where none belongs is reported as (§2.5).
const MISPLACED_MUT: &str = "`mut` marks only a local, an arm's binding or a parameter";

/// What a `mut` parameter or proc-type parameter with a `~` or a default is reported as
/// (§8.1): it is the caller's variable, which a call always passes.
const MUT_PARAM_POSITIONAL: &str = "a mut parameter is positional";
const MUT_PARAM_DEFAULT: &str = "a mut parameter takes no default";

/// What a slot's `mut` parameter is reported as (§10.3).
const MUT_SLOT_PARAM: &str = "a slot's parameter takes no mut";

/// The hints of a misplaced `mut`, by where it stands.
const MUT_ON_DECL: &str = "drop the mut: what :: declares never changes";
const MUT_ON_LOOP_VARIABLE: &str =
    "drop the mut: a loop variable never changes; copy it into a local with mut copy := <name>";
const MUT_ON_FIELD: &str =
    "drop the mut: a field changes through the mut name that holds its struct";
const MUT_ON_DISCARD: &str = "drop the mut: _ binds nothing";
const MUT_ON_LITERAL: &str = "drop the mut: a literal binds nothing";
const MUT_ON_MEMBER: &str =
    "drop the mut: a member binds through its places, as in Member(mut name)";
const PLACE: &str = "a name to bind, _ or a literal";
const MUT_ON_ASSIGNMENT: &str = "write mut before a name := declares: mut <name> := …";

/// The member of a result that worked (§5.4): `Ok(value)` builds one, and `Ok(v)` matches
/// one.
pub const OK_MEMBER: &str = "Ok";

/// The member of a result that did not work (§5.4): `Err(error)` builds one, and `Err(e)`
/// matches one.
pub const ERR_MEMBER: &str = "Err";

/// Which of a result's members `name` is: `Some(true)` for `Ok`, `Some(false)` for `Err`,
/// `None` for any other name.
pub(crate) fn result_member(name: &str) -> Option<bool> {
    match name {
        OK_MEMBER => Some(true),
        ERR_MEMBER => Some(false),
        _ => None,
    }
}

/// The word after an import's path that names what it binds (§3.4): `import "x" as y`.
pub const IMPORT_AS: &str = "as";

/// Every word a type is spelled with: the primitives, then `list`, `map` and `result`.
#[must_use]
pub fn type_words() -> Vec<&'static str> {
    PRIMITIVE_TYPES
        .iter()
        .map(|(word, _)| *word)
        .chain([LIST_TYPE, MAP_TYPE, RESULT_TYPE])
        .collect()
}

/// Whether `name` is the word of a global type that takes types in brackets (§5.1),
/// `list`, `map` or `result`.
pub(crate) fn is_global_type(name: &str) -> bool {
    [LIST_TYPE, MAP_TYPE, RESULT_TYPE].contains(&name)
}

/// The error for the brackets of the call written `shown` that makes an agent, at
/// `span`, when they hold no type (reference §7.4).
pub(crate) fn reply_not_a_type(span: Span, shown: &str) -> Diagnostic {
    Diagnostic::error(
        span,
        format!("the brackets after {shown} hold its reply type"),
    )
    .hint(format!("write a type, as in {shown}[list[Bad_File]](…)"))
}

/// The type expression `expr` spells, when it spells one (§3.7): a type argument's own
/// type; a name, `Row` or `str`, and [`RETIRED_STR`] read as `str`; a qualified name,
/// `shared.Repo`; `list[…]` of one, or `map[…]` of one read as keyed by `str`, as
/// [`map_without_key`] reads it, with a recognised `List` or `Map` read as the type it means;
/// a name or qualified name with one type in brackets, `Box[int]` (§5.8); or one in
/// parentheses. Each part takes its expression's span. A map with its key, `map[str, int]`,
/// reads as no expression, so the brackets it stands in read it as a type and it comes here
/// as an [`ExprKind::Type`].
pub(crate) fn expr_type(expr: &Expr) -> Option<Type> {
    let kind = match &expr.kind {
        ExprKind::Type(ty) => return Some((**ty).clone()),
        ExprKind::Name(word) => match PRIMITIVE_TYPES.iter().find(|(name, _)| name == word) {
            Some((_, kind)) => kind.clone(),
            None if word == RETIRED_STR => TypeKind::String,
            None => TypeKind::Named(QName {
                segments: vec![Ident {
                    name: word.clone(),
                    span: expr.span,
                }],
                span: expr.span,
            }),
        },
        ExprKind::Field {
            base,
            member: Member::Name(member),
        } => {
            let ExprKind::Name(first) = &base.kind else {
                return None;
            };
            let first = Ident {
                name: first.clone(),
                span: base.span,
            };
            TypeKind::Named(QName {
                segments: vec![first, member.clone()],
                span: expr.span,
            })
        }
        ExprKind::Index { base, index } => {
            if let ExprKind::Name(word) = &base.kind {
                let item = || expr_type(index).map(Box::new);
                let kind = match retired_type(word).unwrap_or(word) {
                    LIST_TYPE => Some(TypeKind::List(item()?)),
                    MAP_TYPE => {
                        let key = Type {
                            kind: TypeKind::String,
                            span: base.span,
                        };
                        Some(TypeKind::Map(Box::new(key), item()?))
                    }
                    _ => None,
                };
                if let Some(kind) = kind {
                    return Some(Type {
                        kind,
                        span: expr.span,
                    });
                }
            }
            // A struct's types, or a reply type, in brackets after its name.
            let TypeKind::Named(name) = expr_type(base)?.kind else {
                return None;
            };
            TypeKind::Applied {
                name: Box::new(name),
                args: vec![expr_type(index)?],
            }
        }
        ExprKind::Paren(inner) => expr_type(inner)?.kind,
        _ => return None,
    };
    Some(Type {
        kind,
        span: expr.span,
    })
}

/// The error at `span` for [`RETIRED_STR`] written as a type (§5.1): the unknown type any
/// misspelling there is, whose hint writes `str`.
pub(crate) fn string_is_str(span: Span) -> Diagnostic {
    crate::resolve::unknown_type(span, RETIRED_STR, "write str".to_owned())
}

/// The global type a recognised capitalised word means, `list` for `List`, when `word` is
/// one of [`RETIRED_ITEM_TYPES`] or [`RETIRED_RESULT`].
pub(crate) fn retired_type(word: &str) -> Option<&'static str> {
    if word == RETIRED_RESULT {
        return Some(RESULT_TYPE);
    }
    RETIRED_ITEM_TYPES
        .iter()
        .find(|(old, _)| *old == word)
        .map(|(_, new)| *new)
}

/// The error at `span` for `old`, a recognised capitalised word written as a type that means
/// the global type `new` (§5.1): the unknown type any misspelling there is, whose hint
/// writes `new`.
pub(crate) fn retired_type_word(span: Span, old: &str, new: &str) -> Diagnostic {
    crate::resolve::unknown_type(span, old, format!("write {new}"))
}

/// The error at `span` for a map type written with one type, `value` as the source writes
/// it, in its brackets (§5.1): a map's type names its key and its value, and the hint writes
/// `value` keyed by `str`, the key such a type is read with.
pub(crate) fn map_without_key(span: Span, value: &str) -> Diagnostic {
    Diagnostic::error(span, "a map's type names its key and its value")
        .hint(format!("write map[str, {}]", snippet(value)))
}

/// "nesting deeper than [`MAX_DEPTH`]" at `span`; the lexer reports a `#{…}` nested
/// past it with the same error.
pub(crate) fn nesting_too_deep(span: Span) -> Diagnostic {
    Diagnostic::error(span, format!("nesting deeper than {MAX_DEPTH}")).hint(format!(
        "brackets, blocks, bodies, operator chains and interpolations nest at most {MAX_DEPTH} deep"
    ))
}

/// "positional parameter `name` follows a named-only one" at `span`, in a proc's parameters
/// or a proc type's (§8.1, §5.1).
pub(crate) fn positional_after_named(span: Span, name: &str) -> Diagnostic {
    Diagnostic::error(
        span,
        format!("positional parameter {name} follows a named-only one"),
    )
    .hint(format!("move {name} before the ~ parameters"))
}

/// "required parameter `name` follows a defaulted one" at `span`, in a proc's parameters
/// or a proc type's (§8.1, §5.1), whose hint ends with `remedy`, how the parameter gets a
/// default there.
pub(crate) fn required_after_default(span: Span, name: &str, remedy: &str) -> Diagnostic {
    Diagnostic::error(
        span,
        format!("required parameter {name} follows a defaulted one"),
    )
    .hint(format!(
        "move {name} before the defaulted parameters, or {remedy}"
    ))
}

/// How the error for a slot written without its `proc` ends, which
/// [`writes_a_slot_without_proc`] reads.
const SLOT_WITHOUT_PROC: &str = "needs proc before its parameters";

/// How the error for a slot's `proc` with no parameter list ends.
const SLOT_WITHOUT_PARENS: &str = "needs parentheses after proc";

/// The error for a reply type written after `->` in a type, which
/// [`writes_a_retired_agent_spelling`](crate::writes_a_retired_agent_spelling) reads.
pub(crate) const REPLY_ARROW: &str = "a reply type is written in brackets";

/// The error for `!` written as a type anywhere but alone after the `->` of a proc or a
/// proc type (§8.1).
const NEVER_ELSEWHERE: &str = "`!` is written only after the `->` of a proc or a proc type";

/// The error for `nil` written as a type anywhere but as a result's value type (§5.4).
const NIL_ELSEWHERE: &str = "`nil` is a type only as a result's value type";

/// The error for `_` written as a type anywhere but as a result's value type at the top of a
/// proc parameter's type (§5.4).
pub(crate) const DISCARD_ELSEWHERE: &str =
    "`_` stands only for a result's value in a parameter's type";

/// The error for a name given to a value an enum's member carries, in its declaration
/// or where it is built (§5.2).
pub(crate) const NAMELESS_VALUES: &str = "the values a member carries have no names";

/// Whether `diagnostic` is the error for a slot written without its `proc`,
/// `on_run(run: afkd.Run) { … }` (§10.3). The repo's own files and examples must give
/// none.
#[must_use]
pub fn writes_a_slot_without_proc(diagnostic: &Diagnostic) -> bool {
    diagnostic.severity == Severity::Error && diagnostic.message.ends_with(SLOT_WITHOUT_PROC)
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

/// Parses one package file's text, in a load that knows the agent kinds `agents`.
#[must_use]
pub fn parse(src: &str, agents: &'static [AgentDecl]) -> Parsed {
    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "`Parser::file` names one parser lifetime; `run` takes a step for any"
    )]
    let (mut file, diagnostics, rest) = run(src, agents, |parser| parser.file());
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

/// Parses a settings-only file's text, a plugin config file (§16.4), which holds `key value`
/// settings and no `package` line, import, declaration or code, in a load that knows the agent
/// kinds `agents`.
#[must_use]
pub fn parse_settings(src: &str, agents: &'static [AgentDecl]) -> ParsedSettings {
    let (mut body, diagnostics, rest) = run(src, agents, |parser| {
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

/// Lexes `src`, parses its tokens with `top` in a load that knows the agent kinds
/// `agents`, and returns the result with the lexical and syntax errors merged in source
/// order, none starting inside a lexical error, and what the trivia pass needs.
fn run<T>(
    src: &str,
    agents: &'static [AgentDecl],
    top: impl FnOnce(&mut Parser<'_>) -> T,
) -> (T, Vec<Diagnostic>, Rest) {
    let lexed = lex(src);
    let broken: Vec<Span> = lexed.diagnostics.iter().map(|d| d.span).collect();
    let mut parser = Parser::new(src, lexed.tokens, &broken, 0, false, agents);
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

/// Whose parameters are read, which decides whether a name alone is an error.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ParamsOf {
    /// A proc declared with `::`, whose parameters each need a type or a default.
    Declared,
    /// A proc written inline, whose types may be left out (§6.4).
    Inline,
}

/// What a `proc(…)` type is read as.
#[derive(Clone, Copy)]
enum ProcTypeAt {
    /// A type like any other (§5.1): a proc value's.
    Type,
    /// A proc type alias's whole value, `My_Proc :: proc() -> int, str`, whose return
    /// list runs to the end of its line.
    Alias,
}

/// Whose return types are read, which decides how far the list reaches: the whole of
/// a bare, comma-separated list, or the one type after the `->`.
#[derive(Clone, Copy)]
enum RetsAt {
    /// A proc declaration's, the whole list to its `{`.
    Decl,
    /// A proc type alias's, the whole list to the end of its line.
    Alias,
    /// A proc type's nested in another type, a parameter list, a return list or a
    /// field: one type.
    Type,
    /// A reply type's after an agent kind or a named type, where `->` is no proc's: one
    /// type.
    Reply,
    /// An inline proc's where a list reads it, as an argument, a list item or a field:
    /// one type, and a `,` after it is reported.
    Inline,
}

impl RetsAt {
    /// Whether the whole comma-separated list is read, not one type.
    fn whole(self) -> bool {
        matches!(self, Self::Decl | Self::Alias)
    }
}

/// The bracketed, comma-separated lists, which share the §2.6 comma rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Noun {
    List,
    Map,
    Args,
    Params,
    /// A struct's fields, declared or set in a literal.
    Fields,
    /// An enum's members.
    Members,
    /// The types of the values an enum's member carries.
    Values,
    /// The places of a member's pattern, `Failed(why, _)`.
    Places,
}

impl Noun {
    fn open(self) -> &'static str {
        match self {
            Self::List => "[",
            Self::Map | Self::Fields | Self::Members => "{",
            Self::Args | Self::Params | Self::Values | Self::Places => "(",
        }
    }

    fn close(self) -> TokenKind {
        match self {
            Self::List => TokenKind::RBracket,
            Self::Map | Self::Fields | Self::Members => TokenKind::RBrace,
            Self::Args | Self::Params | Self::Values | Self::Places => TokenKind::RParen,
        }
    }

    fn close_str(self) -> &'static str {
        match self {
            Self::List => "]",
            Self::Map | Self::Fields | Self::Members => "}",
            Self::Args | Self::Params | Self::Values | Self::Places => ")",
        }
    }

    /// What its items are called, in "missing `,` between …".
    fn items(self) -> &'static str {
        match self {
            Self::List => "list items",
            Self::Map => "map entries",
            Self::Args => "arguments",
            Self::Params => "parameters",
            Self::Fields => "fields",
            Self::Members => "members",
            Self::Values => "value types",
            Self::Places => "places",
        }
    }

    /// What the whole is called, in "trailing `,` in a one-line …".
    fn whole(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Map => "map",
            Self::Args => "argument list",
            Self::Params => "parameter list",
            Self::Fields => "field list",
            Self::Members => "member list",
            Self::Values => "value type list",
            Self::Places => "pattern",
        }
    }

    /// Whether `kind` can start one of its items, so a missing `,` before it is the
    /// likely mistake.
    fn starts_item(self, kind: &TokenKind) -> bool {
        match self {
            Self::List => starts_expr(kind),
            Self::Args => starts_expr(kind) || *kind == TokenKind::Tilde,
            Self::Map => matches!(kind, TokenKind::Ident(_) | TokenKind::Str(_)),
            Self::Members | Self::Values => matches!(kind, TokenKind::Ident(_)),
            Self::Fields | Self::Places => {
                matches!(kind, TokenKind::Ident(_) | TokenKind::Kw(Keyword::Mut))
            }
            Self::Params => matches!(
                kind,
                TokenKind::Ident(_) | TokenKind::Tilde | TokenKind::Kw(Keyword::Mut)
            ),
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
        let gap = if self.last.fenced {
            gap.split_once('\n').map_or("", |(_, rest)| rest)
        } else {
            gap
        };
        self.spans_lines |= gap.contains('\n');
        self.before = self.last.span.end;
        self.last = piece;
    }
}

/// A parser's place and what it has reported, which [`Parser::rewind`] goes back to.
struct Mark {
    pos: usize,
    last_end: usize,
    diags: usize,
    retired: usize,
    depth: usize,
    too_deep: bool,
    map_depth: usize,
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
    /// How many of `diags` report a type word the parser recognises, `List` or `string`, or a
    /// map written with one type, `map[int]`.
    retired: usize,
    /// The spans of the file's lexical errors.
    broken: &'s [Span],
    /// Current nesting, against [`MAX_DEPTH`].
    depth: usize,
    /// "nesting deeper than [`MAX_DEPTH`]" has been reported.
    too_deep: bool,
    /// Inside a map literal's braces, where line breaks are insignificant (§2.3).
    map_depth: usize,
    /// Parsing the head of an `if`, `match`, `for … in` or `with`, outside any bracket: a
    /// `{` after a bare type-like name there opens the head's block unless it reads as a
    /// struct literal by what follows it (see `at_struct_lit`).
    in_head: bool,
    /// Parsing one `#{…}`, whose end reads as its `}`.
    in_interp: bool,
    /// Where the type of a proc parameter starts, while it is about to be read: a result's
    /// value type may be `_` there (§5.4). [`Parser::ty_inner`] takes it, and a nested type
    /// starts elsewhere, so none inherits it.
    discard_at: Option<usize>,
    /// Where the `proc` on the right of a `:=`, `=` or `return` starts, while it is about
    /// to be read: its return list is the whole list up to its `{`, where an inline proc
    /// elsewhere reads one type. [`Parser::inline_proc`] takes it.
    list_rets_at: Option<usize>,
    /// The agent kinds the load knows, whose types a hint names.
    agents: &'static [AgentDecl],
}

impl<'s> Parser<'s> {
    fn new(
        src: &'s str,
        tokens: Vec<Token>,
        broken: &'s [Span],
        depth: usize,
        in_interp: bool,
        agents: &'static [AgentDecl],
    ) -> Self {
        debug_assert!(
            matches!(tokens.last().map(|t| &t.kind), Some(TokenKind::Eof)),
            "the token stream ends at `Eof`"
        );
        Self {
            src,
            closers: closers(&tokens),
            tokens,
            pos: 0,
            last_end: 0,
            diags: Vec::new(),
            retired: 0,
            broken,
            depth,
            too_deep: false,
            map_depth: 0,
            in_head: false,
            in_interp,
            discard_at: None,
            list_rets_at: None,
            agents,
        }
    }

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

    /// How a message names `token`.
    fn describe(&self, token: &Token) -> String {
        match &token.kind {
            TokenKind::Str(_) => "a string".into(),
            TokenKind::Fenced(_) => "a backtick string".into(),
            TokenKind::Shell(_) | TokenKind::ShellOptions(_) => "a `$` line".into(),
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
                "`~` makes a jitter range only as a setting's value, `every 1m~3m`, \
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

    /// Reports the `mut` at `span`, where none belongs, with `hint` saying what to write
    /// instead; parsing goes on without it.
    fn misplaced_mut(&mut self, span: Span, hint: &str) {
        self.diags
            .push(Diagnostic::error(span, MISPLACED_MUT).hint(hint));
    }

    /// [`misplaced_mut`](Self::misplaced_mut) for a `mut` that may not have been written.
    fn stray_mut(&mut self, mutable: Option<Span>, hint: &str) {
        if let Some(span) = mutable {
            self.misplaced_mut(span, hint);
        }
    }

    /// Reports the `mut` at `span` on a slot's parameter, with `hint`; parsing goes on
    /// without it.
    fn mut_slot_param(&mut self, span: Span, hint: &str) {
        self.diags
            .push(Diagnostic::error(span, MUT_SLOT_PARAM).hint(hint));
    }

    /// The `mut` here, if one is written, and its span.
    fn eat_mut(&mut self) -> Option<Span> {
        self.eat(&TokenKind::Kw(Keyword::Mut))
    }

    /// The `mut` before a name that binds, if one is written. Before `_`, which binds
    /// nothing, it is reported and dropped.
    fn eat_binding_mut(&mut self) -> Option<Span> {
        let mutable = self.eat_mut()?;
        if matches!(self.peek_kind(), TokenKind::Ident(word) if word == "_") {
            self.misplaced_mut(mutable, MUT_ON_DISCARD);
            return None;
        }
        Some(mutable)
    }

    /// Whether the word here, `let`, `var` or `const`, is followed by the name it declares,
    /// after a `mut` if one is written.
    fn foreign_binding(&self) -> bool {
        match self.nth(1) {
            TokenKind::Ident(_) => true,
            TokenKind::Kw(Keyword::Mut) => matches!(self.nth(2), TokenKind::Ident(_)),
            _ => false,
        }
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

    /// Skips to the next token `stop` accepts outside nested groups, or a `}` closing an
    /// enclosing block, or the end of the file, consuming none of them.
    fn skip_to(&mut self, stop: impl Fn(&TokenKind) -> bool) {
        let mut depth = 0usize;
        loop {
            let kind = &self.tokens[self.pos].kind;
            match kind {
                TokenKind::Eof => return,
                kind if depth == 0 && (stop(kind) || *kind == TokenKind::RBrace) => return,
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
            self.advance();
        }
    }

    /// Skips to the next line break or `;` (consumed), or to the `}` closing the
    /// current block (left for its owner), stepping over whole bracketed groups.
    fn resync(&mut self) {
        self.skip_to(|kind| matches!(kind, TokenKind::Newline | TokenKind::Semi));
        match self.tokens[self.pos].kind {
            TokenKind::Newline => self.advance(),
            TokenKind::Semi => {
                self.advance();
                if self.tokens[self.pos].kind == TokenKind::Newline {
                    self.advance();
                }
            }
            _ => {}
        }
    }

    /// Skips past the `close` that ends the group being read, stepping over nested
    /// groups; stops before a `}` that closes an enclosing block.
    fn skip_to_closer(&mut self, close: &TokenKind) {
        self.skip_to(|kind| kind == close);
        // A `}` that is `close` itself ends the group, so it is consumed too.
        if self.tokens[self.pos].kind == *close {
            self.advance();
        }
    }

    /// Skips to the end of the comma-list item being read, in a list closed by
    /// `close`: before the next `,` or `close` outside nested groups, or a `}` that
    /// closes an enclosing block.
    fn skip_to_item_end(&mut self, close: &TokenKind) {
        self.skip_to(|kind| kind == close || *kind == TokenKind::Comma);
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
        if let Ok(part) = read(self) {
            Ok(part)
        } else {
            self.recover_item(close)?;
            Ok(error(self.since(start)))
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
            description: None,
        }
    }

    /// A settings-only file: `key value` lines to the end, each other top-level form
    /// reported and skipped.
    fn settings_file(&mut self) -> Body {
        const SETTINGS_ONLY: &str = "a plugin's config file holds settings only";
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

    /// Whether the identifier here starts a declaration: `name ::`, or `name[A, B] ::`.
    fn at_decl(&self) -> bool {
        self.nth(1) == &TokenKind::ColonColon || self.brackets_before_decl(self.pos + 1)
    }

    /// Whether the token at `at` opens brackets that a `::` directly follows, the type
    /// parameters of a declaration: `first[T] ::`.
    fn brackets_before_decl(&self, at: usize) -> bool {
        self.tokens
            .get(at)
            .is_some_and(|t| t.kind == TokenKind::LBracket)
            && self
                .closers
                .get(at)
                .and_then(|&close| self.tokens.get(close.checked_add(1)?))
                .is_some_and(|next| next.kind == TokenKind::ColonColon)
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

    /// `import "path" [as alias]`: a package, `std:fs` or `@scope/name` (§3.4).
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
        let alias = if matches!(self.peek_kind(), TokenKind::Ident(word) if word == IMPORT_AS) {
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
                if word == "test" && matches!(self.nth(1), TokenKind::Str(_)) =>
            {
                self.test_block().map(Item::Test)
            }
            TokenKind::Ident(word)
                if matches!(word.as_str(), "let" | "var" | "const") && self.foreign_binding() =>
            {
                Err(self.foreign_constant())
            }
            TokenKind::Ident(word)
                if matches!(word.as_str(), "fn" | "def" | "function" | "func")
                    && matches!(self.nth(1), TokenKind::Ident(_)) =>
            {
                Err(self.foreign_proc())
            }
            TokenKind::Kw(Keyword::Mut) if matches!(self.nth(1), TokenKind::Ident(_)) => {
                let span = self.bump();
                self.misplaced_mut(span, MUT_ON_DECL);
                self.decl().map(Item::Decl)
            }
            TokenKind::Ident(_) => self.decl().map(Item::Decl),
            TokenKind::Kw(Keyword::Package) => Err(self.package_line()),
            &TokenKind::Kw(kw) if self.nth(1) == &TokenKind::ColonColon => {
                Err(self.reserved("a declaration", kw))
            }
            _ => Err(self.expected("a declaration")),
        }
    }

    /// `test "name" { … }`: a test of the package (§3.8). The name is a plain string.
    fn test_block(&mut self) -> PResult<Test> {
        let start = self.bump().start;
        let lit = self.str_lit();
        let name = lit.plain().unwrap_or_else(|| {
            self.diags.push(
                Diagnostic::error(lit.span, "a test's name is a plain string")
                    .hint("a test is named by its text; it cannot interpolate"),
            );
            String::new()
        });
        let body = self.block()?;
        Ok(Test {
            name,
            name_span: lit.span,
            body,
            span: self.since(start),
            trivia: Trivia::NONE,
        })
    }

    /// `name :: value`, or `name[A, B] :: proc(…) { … }`, a proc that takes type parameters
    /// (§8.7).
    fn decl(&mut self) -> PResult<Decl> {
        let name = self.ident("a declaration")?;
        let type_params = if self.brackets_before_decl(self.pos) {
            Some(self.type_params(&name.name)?)
        } else {
            None
        };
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
            TokenKind::Kw(Keyword::Proc) if self.proc_has_block() => {
                DeclValue::Proc(self.proc(&name.name)?)
            }
            // A proc type with no block names a type, whatever the name's case, which the
            // naming check judges (§5.12).
            TokenKind::Kw(Keyword::Proc) => DeclValue::Alias(AliasDecl {
                type_params: Vec::new(),
                ty: self.proc_type(Some(&name.name), ProcTypeAt::Alias)?,
            }),
            TokenKind::Kw(Keyword::Struct) => DeclValue::Struct(self.struct_decl()?),
            TokenKind::Kw(Keyword::Enum) => DeclValue::Enum(self.enum_decl()?),
            _ => match self.alias_type(&name.name, type_params.as_ref().map_or(&[], |(p, _)| p)) {
                Some(ty) => DeclValue::Alias(AliasDecl {
                    type_params: Vec::new(),
                    ty,
                }),
                None => self.value_decl(&name.name)?,
            },
        };
        let mut value = value;
        match (type_params, &mut value) {
            (Some((params, _)), DeclValue::Proc(proc)) => proc.type_params = params,
            (Some((params, _)), DeclValue::Struct(decl)) => decl.type_params = params,
            (Some((params, _)), DeclValue::Alias(alias)) => alias.type_params = params,
            (Some((_, brackets)), _) => {
                let written = &name.name;
                self.diags.push(
                    Diagnostic::error(
                        brackets,
                        "type parameters are written only on a proc, a struct or a type alias",
                    )
                    .hint(format!(
                        "drop the brackets, or declare one of those: {written}[T] :: struct {{ … }}"
                    )),
                );
            }
            (None, _) => {}
        }
        Ok(Decl {
            span: self.since(name.span.start),
            name,
            value,
            trivia: Trivia::NONE,
            description: None,
        })
    }

    /// The type parameters in the brackets after the name `name` of a declaration, `[A,
    /// B]`, at the `[`, and the brackets' span: each named as a type is, which the naming
    /// check judges.
    fn type_params(&mut self, name: &str) -> PResult<(Vec<Ident>, Span)> {
        let start = self.bump().start;
        let mut params = Vec::new();
        if !self.at(&TokenKind::RBracket) {
            loop {
                params.push(self.ident("a type parameter, a name such as T")?);
                if self.eat(&TokenKind::Comma).is_none() {
                    break;
                }
            }
        }
        self.expect(&TokenKind::RBracket, "`,` or `]`")?;
        let span = self.since(start);
        if params.is_empty() {
            self.diags.push(
                Diagnostic::error(
                    span,
                    format!("the brackets after {name} name no type parameter"),
                )
                .hint(format!("write one, as in {name}[T]")),
            );
        }
        Ok((params, span))
    }

    /// What the declaration of `name` declares when it names no type: a definition, a
    /// struct body, a constant or an agent.
    fn value_decl(&mut self, name: &str) -> PResult<DeclValue> {
        match self.peek_kind() {
            TokenKind::Ident(word) => match self.def_kind(word) {
                Some(kind) => Ok(DeclValue::Def(self.definition(name, kind)?)),
                None if self.at_struct_body() => Ok(DeclValue::StructBody(self.struct_body()?)),
                None => self.const_or_agent(),
            },
            _ => self.const_or_agent(),
        }
    }

    /// The type after `Name ::` when the name is spelled as a type's and what follows reads
    /// as one (§5.12), or none, with the parse back where it was: a type that reads with no
    /// error but a recognised type word's, `List` or `string`, or a map's written with one
    /// type, `map[int]`, and ends the declaration, and whose name, if it is one, reads as a
    /// type's too. So `Step :: shared.Step` and `Paths :: list[str]` name types, and `Step ::
    /// retry`, `Step :: MAX` and `Step :: Verdict.Approved` are values. A name a constant may
    /// have too, a lone capital such as `A`, names a type only when no value is written so, so
    /// `A :: list[A]` and `A :: B?` are aliases and `A :: B` a constant. A name among
    /// `params`, the type parameters in brackets on the declaration's name, reads as a type,
    /// so `Id[T] :: T` is an alias.
    fn alias_type(&mut self, name: &str, params: &[Ident]) -> Option<Type> {
        if !is_type_cased(name) {
            return None;
        }
        let only_ada = !type_like(name);
        let mark = self.mark();
        if let Ok(ty) = self.ty(Some(name)) {
            let ends = matches!(
                self.peek_kind(),
                TokenKind::Newline | TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
            );
            let named = matches!(ty.kind, TypeKind::Named(_) | TypeKind::Applied { .. });
            let own = match &ty.kind {
                TypeKind::Named(name) => match name.segments.as_slice() {
                    [one] => params.iter().any(|param| param.name == one.name),
                    _ => false,
                },
                _ => false,
            };
            let typed = own || (spelled_as_type(&ty) && !(only_ada && named));
            // A recognised type word was reported and read as the type it means, so it keeps
            // the type.
            let reported = self.diags.len() - mark.diags == self.retired - mark.retired;
            if ends && reported && typed {
                return Some(ty);
            }
        }
        self.rewind(&mark);
        None
    }

    /// Whether the `proc` here opens a proc's header, `proc(…) -> T {`, rather than a proc
    /// type with no block (§5.12): the first token after it outside brackets that opens a
    /// block or ends the line says which. A bracket left open is read as a proc, whose parse
    /// reports it.
    fn proc_has_block(&self) -> bool {
        let mut i = self.pos + 1;
        while let Some(token) = self.tokens.get(i) {
            match token.kind {
                TokenKind::LBrace => return true,
                TokenKind::Newline | TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof => {
                    return false;
                }
                TokenKind::LParen | TokenKind::LBracket => match self.closers[i] {
                    usize::MAX => return true,
                    close => i = close + 1,
                },
                _ => i += 1,
            }
        }
        false
    }

    /// A constant's value, or the call that makes an agent, `claude.agent[T](…)` (§9.1),
    /// which declares one: its kind and reply type are read off the call. Brackets that
    /// hold no type are reported and the agent kept, replying with text.
    fn const_or_agent(&mut self) -> PResult<DeclValue> {
        let expr = self.expr()?;
        let Some(callee) = agent_callee(&expr) else {
            return Ok(DeclValue::Const(expr));
        };
        let ret = callee.reply.and_then(|reply| {
            let ty = expr_type(reply);
            // Brackets that hold nothing to read are reported as they are parsed.
            if ty.is_none() && !matches!(reply.kind, ExprKind::Error) {
                let shown = &self.src[callee.callee.start..callee.callee.end];
                self.diags.push(reply_not_a_type(reply.span, shown));
            }
            ty
        });
        Ok(DeclValue::Def(Definition {
            kind: DefKind::Agent,
            kind_span: callee.member,
            arg: Some(callee.kind_name()),
            ret,
            body: None,
            span: expr.span,
            call: Some(Box::new(expr)),
            colon_eq: false,
        }))
    }

    /// The definition kind `word`, the next token, starts. `queue` and `jail` are
    /// also a namespace and a prelude call, so only a bare one or one with a body is
    /// a definition; `service` always is, and `agent` before its `(`.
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
            "jail" if bare => Some(DefKind::Sandbox),
            "agent" if self.nth(1) == &TokenKind::LParen => Some(DefKind::Agent),
            "service" => Some(DefKind::Service),
            _ => None,
        }
    }

    /// `queue`, `jail`, `service(kind)` or `agent(kind)`, at the kind word, then that
    /// agent's optional `-> T` and an optional body, declared as `name`.
    fn definition(&mut self, name: &str, kind: DefKind) -> PResult<Definition> {
        let kind_span = self.bump();
        let arg = if matches!(kind, DefKind::Agent | DefKind::Service) {
            // `def_kind` gives `Agent` only before its `(`.
            if !self.at(&TokenKind::LParen) {
                return Err(self.expected("`(` and the service kind, as in `service(interval)`"));
            }
            self.bump();
            let arg = self.qname("the kind")?;
            self.expect(&TokenKind::RParen, "`)`")?;
            Some(arg)
        } else {
            None
        };
        let ret = if kind == DefKind::Agent {
            self.reply_type(Some(name))?
        } else {
            None
        };
        let mut body = if self.at(&TokenKind::LBrace) {
            Some(self.body()?)
        } else {
            None
        };
        // A queue's `slots` is the unknown setting any misspelling there is, whose hint writes
        // `capacity`; the key is rewritten as well as reported, so the checker reads the
        // value (a `capacity 0` still warns) and never adds a second unknown-setting error.
        if let (DefKind::Queue, Some(body)) = (kind, &mut body) {
            for setting in body.settings.iter_mut().filter(|s| s.key.name == "slots") {
                self.diags.push(
                    Diagnostic::error(setting.key.span, "unknown setting \"slots\" for queue")
                        .hint("write capacity"),
                );
                "capacity".clone_into(&mut setting.key.name);
            }
        }
        Ok(Definition {
            kind,
            kind_span,
            arg,
            ret,
            body,
            call: None,
            colon_eq: false,
            span: self.since(kind_span.start),
        })
    }

    /// The `-> T` of an agent declared as a definition or of a written type (§9.3), of the one
    /// named `owner`, or none: the one type after the `->`, where no list is read.
    fn reply_type(&mut self, owner: Option<&str>) -> PResult<Option<Type>> {
        Ok(self.rets(owner, RetsAt::Reply)?.into_iter().next())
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

    /// `proc(params) -> T { body }` or `-> A, B { body }` (§8, §7.6), declared as `name`.
    fn proc(&mut self, name: &str) -> PResult<Proc> {
        let start = self.bump().start;
        let Some(open) = self.eat(&TokenKind::LParen) else {
            return Err(self.expected("`(` and the parameters"));
        };
        let params = self.comma_list(open, Noun::Params, |p| p.param(ParamsOf::Declared));
        let rets = self.rets(Some(name), RetsAt::Decl)?;
        let body = self.block()?;
        Ok(Proc {
            type_params: Vec::new(),
            params,
            rets,
            body,
            span: self.since(start),
        })
    }

    /// The return types after the parameters of a proc or a proc type, of the one named
    /// `owner`, at `at`: `-> T`, a bare list `-> A, B` where `at` reads the whole list, or
    /// none. One type in parentheses is that type, so `-> (T)?` returns a `T?`; each item
    /// takes its own `?`, so `-> A, B?` makes only `B` optional. An item that fails to
    /// parse is skipped and an `Error` type stands in, so the proc still returns as many
    /// values.
    fn rets(&mut self, owner: Option<&str>, at: RetsAt) -> PResult<Vec<Type>> {
        if self.eat(&TokenKind::Arrow).is_none() {
            return Ok(Vec::new());
        }
        self.ret_list(owner, at)
    }

    /// The types [`rets`](Self::rets) reads after the `->`: `T`, a list `A, B` where `at`
    /// reads the whole one, or `!` alone after a proc's or a proc type's.
    fn ret_list(&mut self, owner: Option<&str>, at: RetsAt) -> PResult<Vec<Type>> {
        if self.at(&TokenKind::LParen) && self.nth(1) == &TokenKind::RParen {
            self.bump();
            let hint = "name the types it returns, or drop `-> ()` to return nothing";
            return Err(self.expected_hint("a return type", hint.to_owned()));
        }
        if !at.whole() {
            return Ok(vec![self.ret_item(owner, at, false)?]);
        }
        // A declaration's list ends at its `{`, an alias's at the end of its line.
        let end = match at {
            RetsAt::Alias => TokenKind::Newline,
            _ => TokenKind::LBrace,
        };
        let mut rets = vec![self.item_part(&end, |p| p.ret_item(owner, at, true), error_type)?];
        while self.eat(&TokenKind::Comma).is_some() {
            rets.push(self.item_part(&end, |p| p.ty(owner), error_type)?);
        }
        Ok(rets)
    }

    /// The first type of a return list at `at`, `whole` if the list is read whole: `!` is
    /// the type `Never` where a proc's or a proc type's list starts, and in a whole list
    /// only if no `,` follows, since `!` stands alone.
    fn ret_item(&mut self, owner: Option<&str>, at: RetsAt, whole: bool) -> PResult<Type> {
        let alone = !whole || self.nth(1) != &TokenKind::Comma;
        let reads_never = matches!(
            at,
            RetsAt::Decl | RetsAt::Alias | RetsAt::Type | RetsAt::Inline
        );
        if reads_never && alone && self.at(&TokenKind::Bang) {
            let span = self.bump();
            self.never_optional(at);
            return Ok(Type {
                kind: TypeKind::Never,
                span,
            });
        }
        self.ty(owner)
    }

    /// Reports a `?` or `??` after the `!` a proc or a proc type at `at` returns, once, and
    /// eats every mark, so a proc type does not read them as its own.
    fn never_optional(&mut self, at: RetsAt) {
        if !self.at_optional_mark() {
            return;
        }
        let mark = self.bump();
        while self.at_optional_mark() {
            self.bump();
        }
        let hint = match at {
            RetsAt::Type | RetsAt::Alias => {
                "drop the ?, or write (proc(…) -> !)? for a proc value that may be nil"
            }
            RetsAt::Decl | RetsAt::Reply | RetsAt::Inline => "drop the ?",
        };
        self.diags
            .push(Diagnostic::error(mark, "`!` is never optional").hint(hint));
    }

    /// Whether a `?` or `??` is next.
    fn at_optional_mark(&self) -> bool {
        matches!(
            self.peek_kind(),
            TokenKind::Question | TokenKind::QuestionQuestion
        )
    }

    /// `[mut] [~] name: T`, `[mut] [~] name := default` or `[mut] [~] name: T = default`
    /// (§8.1). A type or default that fails to parse is skipped and the parameter keeps its
    /// name, untyped, so the body still knows it.
    fn param(&mut self, of: ParamsOf) -> PResult<Param> {
        let start = self.peek().span.start;
        let mutable = self.eat_mut();
        let named_only = self.eat(&TokenKind::Tilde);
        if let (Some(_), Some(tilde)) = (mutable, named_only) {
            self.diags
                .push(Diagnostic::error(tilde, MUT_PARAM_POSITIONAL).hint("drop the ~"));
        }
        let name = self.ident("a parameter name")?;
        let (ty, default) = if let Ok(tail) = self.param_tail(&name, of) {
            tail
        } else {
            self.recover_item(&TokenKind::RParen)?;
            (None, None)
        };
        if let (Some(_), Some(default)) = (mutable, &default) {
            self.mut_param_default(default.span, &name, ty.as_ref());
        }
        Ok(Param {
            mutable,
            named_only,
            name,
            ty,
            default,
            span: self.since(start),
            trivia: Trivia::NONE,
        })
    }

    /// Reports the default at `span` of a `mut` parameter `name`, of type `ty` if it
    /// writes one.
    fn mut_param_default(&mut self, span: Span, name: &Ident, ty: Option<&Type>) {
        let hint = match ty {
            Some(ty) => format!(
                "drop the default: mut {}: {}",
                name.name,
                &self.src[ty.span.start..ty.span.end]
            ),
            None => format!(
                "write its type in place of the default: mut {}: T",
                name.name
            ),
        };
        self.diags
            .push(Diagnostic::error(span, MUT_PARAM_DEFAULT).hint(hint));
    }

    /// The type and default after a parameter's `name`; a name alone is no error in a proc
    /// written inline, whose types may be read off the type it fits.
    fn param_tail(&mut self, name: &Ident, of: ParamsOf) -> PResult<(Option<Type>, Option<Expr>)> {
        Ok(if self.eat(&TokenKind::Colon).is_some() {
            self.discard_at = Some(self.peek().span.start);
            let ty = self.ty(Some(&name.name));
            self.discard_at = None;
            let ty = ty?;
            let default = match self.eat(&TokenKind::Eq) {
                Some(_) => Some(self.expr()?),
                None => None,
            };
            (Some(ty), default)
        } else if self.eat(&TokenKind::ColonEq).is_some() {
            (None, Some(self.expr()?))
        } else if of == ParamsOf::Inline
            && matches!(self.peek_kind(), TokenKind::Comma | TokenKind::RParen)
        {
            (None, None)
        } else if matches!(self.peek_kind(), TokenKind::Comma | TokenKind::RParen) {
            self.diags.push(
                Diagnostic::error(
                    name.span,
                    format!("parameter `{}` needs a type or a default", name.name),
                )
                .note(
                    "only a slot written in place takes its parameters' types from its kind or \
                     its struct",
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
        let (fields, span) = self.decl_items("struct", Noun::Fields, Self::field_decl)?;
        Ok(StructDecl {
            type_params: Vec::new(),
            fields,
            span,
            end: Trivia::NONE,
        })
    }

    /// The braced items of a `struct` or `enum` declaration, at its keyword
    /// `kw`, read by `item` with line breaks insignificant as in a map literal, and the
    /// declaration's span; an empty one is reported.
    fn decl_items<T>(
        &mut self,
        kw: &str,
        noun: Noun,
        item: impl FnMut(&mut Self) -> PResult<T>,
    ) -> PResult<(Vec<T>, Span)> {
        let (one, example) = match noun {
            Noun::Members => ("member", "A, B"),
            _ => ("field", "field: type, …"),
        };
        let start = self.bump().start;
        let open = self.expect(&TokenKind::LBrace, &format!("`{{` and the {kw}'s {one}s"))?;
        self.map_depth += 1;
        let empty = self.at(&TokenKind::RBrace);
        let items = self.comma_list(open, noun, item);
        self.map_depth -= 1;
        let span = self.since(start);
        if empty {
            let article = if kw == "enum" { "an" } else { "a" };
            self.diags.push(
                Diagnostic::error(span, format!("{article} {kw} declares at least one {one}"))
                    .hint(format!("write its {one}s: `Name :: {kw} {{ {example} }}`")),
            );
        }
        Ok((items, span))
    }

    /// `name: type`, `name: type = default` or `name := default`. A `:` or type that
    /// fails to parse is skipped, an `Error` type standing in for it, so the field keeps
    /// its place and a literal does not also name an unknown field.
    fn field_decl(&mut self) -> PResult<FieldDecl> {
        let mutable = self.eat_mut();
        self.stray_mut(mutable, MUT_ON_FIELD);
        let name = self.ident("a field name")?;
        if self.eat(&TokenKind::ColonEq).is_some() {
            let default = self.item_expr(&TokenKind::RBrace)?;
            return Ok(FieldDecl {
                span: self.since(name.span.start),
                name,
                ty: None,
                default: Some(default),
                trivia: Trivia::NONE,
                description: None,
            });
        }
        let ty = self.item_part(
            &TokenKind::RBrace,
            |p| {
                p.expect(&TokenKind::Colon, "`:` and the field's type")?;
                p.ty(Some(&name.name))
            },
            error_type,
        )?;
        let default = match self.eat(&TokenKind::Eq) {
            Some(_) => Some(self.item_expr(&TokenKind::RBrace)?),
            None => None,
        };
        Ok(FieldDecl {
            span: self.since(name.span.start),
            name,
            ty: Some(ty),
            default,
            trivia: Trivia::NONE,
            description: None,
        })
    }

    /// `proc(name: T, …) -> R` (§5.1, §8.1), at `proc`, of the parameter, field or proc
    /// named `owner`, at `at`: a proc value's type, whose return list is the one type
    /// after the `->` except in an alias's. A parameter without a type is reported, and
    /// read as untyped.
    fn proc_type(&mut self, owner: Option<&str>, at: ProcTypeAt) -> PResult<Type> {
        let start = self.bump().start;
        let open = self.expect(&TokenKind::LParen, "`(` and the proc type's parameters")?;
        let params = self.comma_list(open, Noun::Params, |p| p.type_param(&TokenKind::RParen));
        for param in params.iter().filter(|p| p.ty.is_none()) {
            let name = &param.name.name;
            self.diags.push(
                Diagnostic::error(
                    param.span,
                    format!("parameter `{name}` of a proc type needs a type"),
                )
                .hint(format!("write `{name}: T`")),
            );
        }
        self.type_param_order(&params);
        let rets_at = match at {
            ProcTypeAt::Type => RetsAt::Type,
            ProcTypeAt::Alias => RetsAt::Alias,
        };
        let rets = self.rets(owner, rets_at)?;
        Ok(Type {
            kind: TypeKind::Proc(Box::new(ProcType { params, rets })),
            span: self.since(start),
        })
    }

    /// `[mut] [~] name: T [= _]` in a proc type's parameter list closed by `close` (§5.1).
    /// A value written in place of the `_` is reported and read as one.
    fn type_param(&mut self, close: &TokenKind) -> PResult<TypeParam> {
        let start = self.peek().span.start;
        let mutable = self.eat_mut();
        let named_only = self.eat(&TokenKind::Tilde);
        if let (Some(_), Some(tilde)) = (mutable, named_only) {
            self.diags
                .push(Diagnostic::error(tilde, MUT_PARAM_POSITIONAL).hint("drop the ~"));
        }
        let name = self.ident("a parameter name")?;
        let ty = match self.eat(&TokenKind::Colon) {
            Some(_) => Some(self.item_ty(Some(&name.name), close)?),
            None => None,
        };
        let default = if self.at(&TokenKind::Eq) {
            let written = self.src[start..self.last_end].to_owned();
            self.bump();
            let value = self.item_expr(close)?;
            if !matches!(&value.kind, ExprKind::Name(name) if name == "_") {
                self.diags.push(
                    Diagnostic::error(
                        value.span,
                        "a proc type marks a default with _, not a value",
                    )
                    .hint(format!("write {written} = _")),
                );
            }
            Some(value.span)
        } else {
            None
        };
        if let (Some(_), Some(default)) = (mutable, default) {
            self.mut_param_default(default, &name, ty.as_ref());
        }
        Ok(TypeParam {
            mutable,
            named_only,
            span: self.since(start),
            name,
            ty,
            default,
            trivia: Trivia::NONE,
        })
    }

    /// Reports a proc type's parameter out of a declaration's order (§5.1, §8.1): the
    /// positional ones first, each required one before the defaulted ones.
    fn type_param_order(&mut self, params: &[TypeParam]) {
        let (mut defaulted, mut named) = (false, false);
        for param in params {
            let name = &param.name;
            if param.named_only.is_some() {
                named = true;
            } else if named {
                self.diags
                    .push(positional_after_named(name.span, &name.name));
            } else if param.default.is_none() && param.ty.is_some() && defaulted {
                self.diags
                    .push(required_after_default(name.span, &name.name, "mark it = _"));
            }
            defaulted |= param.default.is_some();
        }
    }

    /// Whether `name :: QName {` here, after the `::`, declares a struct constant as a
    /// settings body: the `{` on the qualified name's line, and not a struct literal's (see
    /// the module docs).
    fn at_struct_body(&self) -> bool {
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
        let TokenKind::Ident(last) = &self.tokens[i].kind else {
            return false;
        };
        let name_end = self.tokens[i].span.end;
        let brace = i + 1;
        !self.src[name_end..self.tokens[brace].span.start].contains('\n')
            && !self.struct_lit_at(brace, name_end, last)
    }

    /// `QName { body }`, a struct constant as a settings body (§5.3), at the header's name.
    /// The resolver judges that the header names a struct.
    fn struct_body(&mut self) -> PResult<StructBody> {
        let header = self.qname("a struct")?;
        let body = self.body()?;
        Ok(StructBody {
            span: self.since(header.span.start),
            header,
            body,
        })
    }

    /// `enum { member, … }` (§5.2), at `enum`. Newlines inside the braces are
    /// insignificant, as in a struct's.
    fn enum_decl(&mut self) -> PResult<EnumDecl> {
        let (members, span) = self.decl_items("enum", Noun::Members, Self::enum_member)?;
        Ok(EnumDecl {
            members,
            span,
            end: Trivia::NONE,
        })
    }

    /// A member, `name` or `name(type, …)`, the types of the values it carries (§5.2). A
    /// place written with a name, `why: str`, is reported, and its type kept; so is an
    /// empty `( )`, and values on a member named `Ok` or `Err`, whose builds are a
    /// result's.
    fn enum_member(&mut self) -> PResult<EnumMember> {
        let name = self.ident("a member name")?;
        let start = name.span.start;
        if result_member(&name.name).is_some() && self.at(&TokenKind::LParen) {
            self.diags.push(
                Diagnostic::error(
                    name.span,
                    format!("a member named {} cannot carry values", name.name),
                )
                .hint(format!(
                    "{}(…) builds a result; pick another name for the member",
                    name.name
                )),
            );
        }
        let Some(open) = self.eat(&TokenKind::LParen) else {
            return Ok(EnumMember {
                span: name.span,
                name,
                values: Vec::new(),
                trivia: Trivia::NONE,
                description: None,
            });
        };
        let mut named = None;
        let values = if self.at(&TokenKind::RParen) {
            let close = self.bump();
            self.diags.push(
                Diagnostic::error(
                    Span::new(open.start, close.end),
                    "a member's ( ) hold at least one type",
                )
                .hint(format!(
                    "write {0} alone, or the types it carries: {0}(str)",
                    name.name
                )),
            );
            Vec::new()
        } else {
            self.comma_list(open, Noun::Values, |p| {
                let at = p.peek().span.start;
                let place =
                    matches!(p.peek_kind(), TokenKind::Ident(_)) && p.nth(1) == &TokenKind::Colon;
                if place {
                    p.bump();
                    p.bump();
                }
                let ty = p.item_ty(None, &TokenKind::RParen)?;
                if place && named.is_none() {
                    named = Some(Span::new(at, ty.span.end));
                }
                Ok(MemberValue {
                    ty,
                    trivia: Trivia::NONE,
                })
            })
        };
        if let Some(at) = named {
            let types: Vec<&str> = values
                .iter()
                .map(|value| &self.src[value.ty.span.start..value.ty.span.end])
                .collect();
            let hint = format!("write {}({})", name.name, types.join(", "));
            self.diags
                .push(Diagnostic::error(at, NAMELESS_VALUES).hint(hint));
        }
        Ok(EnumMember {
            span: self.since(start),
            name,
            values,
            trivia: Trivia::NONE,
            description: None,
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
        let discard_ok = self.discard_at.take() == Some(start);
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
                let name = self.qname("a type")?;
                self.named_type(owner, name)?
            }
            TokenKind::Kw(Keyword::Proc) => self.proc_type(owner, ProcTypeAt::Type)?.kind,
            // `!` anywhere but alone after a proc's `->`, which `ret_list` reads.
            TokenKind::Bang => {
                let span = self.bump();
                self.diags
                    .push(Diagnostic::error(span, NEVER_ELSEWHERE).hint(
                        "a proc that never returns is declared -> !, as in \
                         die :: proc(msg: str) -> ! { … }",
                    ));
                TypeKind::Error
            }
            // `nil` anywhere but as a result's value type, which the `result` arm reads.
            TokenKind::Kw(Keyword::Nil) => {
                let span = self.bump();
                self.diags.push(Diagnostic::error(span, NIL_ELSEWHERE).hint(
                    "a call that gives nothing returns result[nil, E], as in \
                         result[nil, fs.Error]",
                ));
                TypeKind::Error
            }
            // A type in parentheses is the type itself (§5.1): `(proc() -> bool)?`.
            TokenKind::LParen => {
                self.bump();
                let inner = self.ty(owner)?;
                if self.expect(&TokenKind::RParen, "`)`").is_err() {
                    // The parentheses hold one type: skip what is left of them, so a
                    // list in them is one error.
                    self.skip_to_closer(&TokenKind::RParen);
                    return Err(Bail);
                }
                inner.kind
            }
            // `_` anywhere but as a result's value type in a parameter's type, which the
            // `result` arm reads.
            TokenKind::Ident(word) if word == "_" => {
                let span = self.bump();
                self.diags
                    .push(Diagnostic::error(span, DISCARD_ELSEWHERE).hint(
                        "write the type itself; a parameter that reads only a result's error \
                         takes any value as res: result[_, E]",
                    ));
                TypeKind::Error
            }
            TokenKind::Ident(word) => {
                let mut word = word.clone();
                let span = self.bump();
                // Read a recognised container word as the type it means, so nothing cascades.
                if let Some(new) = retired_type(&word) {
                    self.diags.push(retired_type_word(span, &word, new));
                    self.retired += 1;
                    new.clone_into(&mut word);
                }
                match PRIMITIVE_TYPES.iter().find(|(name, _)| *name == word) {
                    Some((_, kind)) => kind.clone(),
                    // Read the recognised word as the type it means, so nothing cascades.
                    None if word == RETIRED_STR => {
                        self.diags.push(string_is_str(span));
                        self.retired += 1;
                        TypeKind::String
                    }
                    None if word == LIST_TYPE => {
                        let what = "`[` and the item type, as in `list[str]`";
                        self.expect(&TokenKind::LBracket, what)?;
                        let item = Box::new(self.ty(owner)?);
                        self.expect(&TokenKind::RBracket, "`]`")?;
                        TypeKind::List(item)
                    }
                    None if word == MAP_TYPE => self.map_type(owner, start, span)?,
                    None if word == RESULT_TYPE => {
                        let what = "`[` and the value and error types, as in \
                                    `result[str, fs.Error]`";
                        self.expect(&TokenKind::LBracket, what)?;
                        // `nil`, a result's value when it gives nothing, is a type here alone.
                        let value = Box::new(match self.peek_kind() {
                            TokenKind::Kw(Keyword::Nil) => Type {
                                span: self.bump(),
                                kind: TypeKind::Nil,
                            },
                            // `_` stands there in a parameter's own type alone.
                            TokenKind::Ident(word) if discard_ok && word == "_" => Type {
                                span: self.bump(),
                                kind: TypeKind::Discard,
                            },
                            _ => self.ty(owner)?,
                        });
                        let what = "`,` and the error type, as in `result[str, fs.Error]`";
                        self.expect(&TokenKind::Comma, what)?;
                        let error = Box::new(self.ty(owner)?);
                        self.expect(&TokenKind::RBracket, "`]`")?;
                        TypeKind::Result(value, error)
                    }
                    None => {
                        if let Some(hint) = lowercase_builtin(&word, self.agents) {
                            let diag = crate::resolve::unknown_type(span, &word, hint);
                            self.diags.push(diag);
                            return Err(Bail);
                        }
                        // A struct, or an unknown type: the resolver's.
                        let name = QName {
                            segments: vec![Ident { name: word, span }],
                            span,
                        };
                        self.named_type(owner, name)?
                    }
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

    /// The brackets of a map type (§5.1), after its word at `word` in a type that starts at
    /// `start`: `map[str, int]`, its key type then its value type. One type alone,
    /// `map[int]`, is reported with a hint that writes it keyed by `str` and read so, as
    /// `map[str, int]`, so nothing cascades.
    fn map_type(&mut self, owner: Option<&str>, start: usize, word: Span) -> PResult<TypeKind> {
        let what = "`[` and the key and value types, as in `map[str, int]`";
        self.expect(&TokenKind::LBracket, what)?;
        let first = self.ty(owner)?;
        if self.eat(&TokenKind::Comma).is_some() {
            let value = self.ty(owner)?;
            self.expect(&TokenKind::RBracket, "`]`")?;
            return Ok(TypeKind::Map(Box::new(first), Box::new(value)));
        }
        self.expect(&TokenKind::RBracket, "`,` or `]`")?;
        let value = &self.src[first.span.start..first.span.end];
        self.diags.push(map_without_key(self.since(start), value));
        self.retired += 1;
        let key = Type {
            kind: TypeKind::String,
            span: word,
        };
        Ok(TypeKind::Map(Box::new(key), Box::new(first)))
    }

    /// The type `name`, with the types in brackets after it if there are any: a reply
    /// type, `claude.Agent[list[Bad_File]]` (§9.3), or a struct's types, `Pair[int, str]`
    /// (§5.8). A reply type after `->` is reported and read as the brackets would be, so
    /// nothing cascades. The checker judges what the name takes.
    fn named_type(&mut self, owner: Option<&str>, name: QName) -> PResult<TypeKind> {
        if self.eat(&TokenKind::LBracket).is_some() {
            let mut args = vec![self.ty(owner)?];
            while self.eat(&TokenKind::Comma).is_some() {
                args.push(self.ty(owner)?);
            }
            self.expect(&TokenKind::RBracket, "`,` or `]`")?;
            return Ok(TypeKind::Applied {
                name: Box::new(name),
                args,
            });
        }
        let reply = if self.at(&TokenKind::Arrow) {
            let start = self.peek().span.start;
            // `-> !` is that error alone: the brackets' hint would write `!` in them.
            let never = self.nth(1) == &TokenKind::Bang;
            let reply = self.reply_type(owner)?;
            if let Some(reply) = reply.as_ref().filter(|_| !never) {
                let hint = format!(
                    "write {}[{}]",
                    &self.src[name.span.start..name.span.end],
                    &self.src[reply.span.start..reply.span.end]
                );
                self.diags
                    .push(Diagnostic::error(self.since(start), REPLY_ARROW).hint(hint));
            }
            reply
        } else {
            None
        };
        Ok(match reply {
            Some(reply) => TypeKind::Applied {
                name: Box::new(name),
                args: vec![reply],
            },
            None => TypeKind::Named(name),
        })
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
        let mut binds = Vec::new();
        loop {
            let mutable = self.eat_mut();
            self.stray_mut(mutable, MUT_ON_LOOP_VARIABLE);
            binds.push(self.ident("a name to bind")?);
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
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
        let lo = self.with_head(true, Self::expr)?;
        let iter = if self.eat(&TokenKind::DotDotLt).is_some() {
            let hi = self.with_head(true, Self::expr)?;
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
                _ => match self.with_head(false, &mut line) {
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

    /// `key value`, `key lo~hi`, `key { … }` or `key proc(params) { … }`. `key lo to hi`,
    /// the old jitter range, is an error whose hint writes `lo~hi`: a value followed by a
    /// name on its line is otherwise never valid, so the name `to` stays free everywhere
    /// else. A slot written without its `proc`, `key(params) { … }`, is an error whose
    /// hint writes it in.
    fn setting(&mut self) -> PResult<Setting> {
        if self.at_kw(Keyword::Package) {
            return Err(self.package_line());
        }
        let key = self.ident("a setting")?;
        let value = match self.peek_kind() {
            TokenKind::LBrace => self.brace_value()?,
            TokenKind::Kw(Keyword::Proc) => SettingValue::Slot(self.slot(&key)?),
            TokenKind::LParen if self.at_slot() => {
                SettingValue::Slot(self.slot_without_proc(&key)?)
            }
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
            if let Some(item) = item {
                items.push(item);
            } else {
                (self.pos, self.last_end, self.depth, self.too_deep) =
                    (pos, last_end, depth, too_deep);
                self.diags.truncate(diags);
                self.dangling_comma(key, comma);
                break;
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

    /// Whether the `(` after a setting's key opens a slot's parameter list written
    /// without its `proc`, `key(params) {`, rather than a parenthesized value.
    fn at_slot(&self) -> bool {
        match (self.nth(1), self.nth(2)) {
            (TokenKind::RParen, _)
            | (TokenKind::Ident(_), TokenKind::Comma | TokenKind::Colon | TokenKind::LBrace) => {
                true
            }
            _ => self.after_brackets(self.index(0)) == Some(&TokenKind::LBrace),
        }
    }

    /// `proc(params) { … }`, the value of the slot `key`, at its `proc`. A `proc` with
    /// no parameter list before its block is reported, and the block is still read as
    /// the slot's, so its statements are not misread as settings.
    fn slot(&mut self, key: &Ident) -> PResult<Slot> {
        let proc = self.bump();
        if self.at(&TokenKind::LParen) {
            return self.slot_after(proc.start);
        }
        let hint = format!(
            "write its parameters after proc, as in {} proc(…) {{ … }}",
            key.name
        );
        if !self.at(&TokenKind::LBrace) {
            return Err(self.expected_hint("`(`", hint));
        }
        self.diags.push(
            Diagnostic::error(proc, format!("slot \"{}\" {SLOT_WITHOUT_PARENS}", key.name))
                .hint(hint),
        );
        let body = self.block()?;
        Ok(Slot {
            params: Vec::new(),
            params_span: proc,
            body,
            span: self.since(proc.start),
        })
    }

    /// `(params) { … }` after the slot `key`, at its `(`: the slot written without its
    /// `proc`. It is read as a slot, so its block is still checked, and reported.
    fn slot_without_proc(&mut self, key: &Ident) -> PResult<Slot> {
        let slot = self.slot_after(self.peek().span.start)?;
        let params: Vec<&str> = slot
            .params
            .iter()
            .map(|p| &self.src[p.span.start..p.span.end])
            .collect();
        self.diags.push(
            Diagnostic::error(
                slot.params_span,
                format!("slot \"{}\" {SLOT_WITHOUT_PROC}", key.name),
            )
            .hint(format!(
                "write {} proc({}) {{ … }}",
                key.name,
                params.join(", ")
            )),
        );
        Ok(slot)
    }

    /// `(params) { … }`, at its `(`, of a slot whose value starts at `start`. A
    /// parameter list missing its `)` ends at the `{`.
    fn slot_after(&mut self, start: usize) -> PResult<Slot> {
        let closed = self.after_brackets(self.index(0)) == Some(&TokenKind::LBrace);
        let open = self.bump();
        let params = if closed {
            self.comma_list(open, Noun::Params, |p| p.slot_param(&TokenKind::RParen))
        } else {
            self.unclosed(open, "(", ")");
            let mut params = Vec::new();
            while matches!(
                self.peek_kind(),
                TokenKind::Ident(_) | TokenKind::Kw(Keyword::Mut)
            ) {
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
            span: self.since(start),
        })
    }

    /// `name` or `name: T`, in a parameter list closed by `close`. A `mut` is reported and
    /// dropped: a slot is passed copies. A type that fails to parse is skipped and an
    /// `Error` type stands in, so the parameter keeps its name.
    fn slot_param(&mut self, close: &TokenKind) -> PResult<SlotParam> {
        if let Some(span) = self.eat_mut() {
            let name = match self.peek_kind() {
                TokenKind::Ident(name) => name.clone(),
                _ => "<name>".to_owned(),
            };
            self.mut_slot_param(
                span,
                &format!("copy it into a local with mut copy := {name}, and change that"),
            );
        }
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

    /// A code block `{ statements }`.
    fn block(&mut self) -> PResult<Block> {
        if !self.at(&TokenKind::LBrace) {
            return Err(self.expected("`{`"));
        }
        self.enter()?;
        let open = self.bump();
        // A block inside a map or struct literal, as an `if` value's, reads its line
        // breaks as statement ends.
        let map_depth = std::mem::take(&mut self.map_depth);
        let (stmts, closed) = self.braced(open, "statements", Self::stmt);
        self.map_depth = map_depth;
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
        // A `mut` is the local's, the first name's of a destructuring or a misplaced one;
        // the arm that takes it leaves none to report below.
        let mut mutable = match self.peek_kind() {
            TokenKind::Kw(Keyword::Mut) if matches!(self.nth(1), TokenKind::Ident(_)) => {
                Some(self.bump())
            }
            _ => None,
        };
        let kind = match self.peek_kind() {
            TokenKind::Kw(Keyword::If) => StmtKind::If(self.if_stmt()?),
            TokenKind::Ident(word) if word == MATCH && self.at_match() => {
                StmtKind::Match(self.match_stmt()?)
            }
            TokenKind::Kw(Keyword::For) => StmtKind::For(self.for_stmt()?),
            TokenKind::Kw(Keyword::Parallel) => {
                let ParallelExpr { max, body } = self.parallel()?;
                StmtKind::Parallel { max, body }
            }
            TokenKind::Kw(Keyword::With) => {
                let WithExpr { scope, body } = self.with()?;
                StmtKind::With { scope, body }
            }
            TokenKind::Kw(Keyword::Jailed) => {
                let JailedExpr { jail, body } = self.jailed()?;
                StmtKind::Jailed { jail, body }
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
            TokenKind::Kw(Keyword::Continue) => {
                self.bump();
                StmtKind::Continue
            }
            TokenKind::LBrace => StmtKind::Block(self.block()?),
            TokenKind::Shell(_) | TokenKind::ShellOptions(_) => StmtKind::Shell(self.shell_line()),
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
                if matches!(word.as_str(), "let" | "var" | "const") && self.foreign_binding() =>
            {
                self.foreign_local()?
            }
            TokenKind::Ident(word) if word == "while" && self.at_condition(1) => {
                let span = self.peek().span;
                self.foreign_keyword(
                    span,
                    "loops are bounded: write `for _ in 0..<n { … }`".to_owned(),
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
            TokenKind::Ident(_) if self.at_decl() => {
                self.stray_mut(mutable.take(), MUT_ON_DECL);
                let decl = self.decl()?;
                // Its type parameters are kept, so its body reads them and reports nothing
                // more.
                if !decl.type_params().is_empty() {
                    let name = &decl.name.name;
                    let what = match decl.value {
                        DeclValue::Struct(_) => "a struct",
                        DeclValue::Alias(_) => "a type alias",
                        _ => "a proc",
                    };
                    self.diags.push(
                        Diagnostic::error(
                            decl.name.span,
                            format!("{what} with type parameters is declared at the top level"),
                        )
                        .hint(format!("move {name} to the top level of the file")),
                    );
                }
                StmtKind::Decl(Box::new(decl))
            }
            &TokenKind::Kw(kw) if self.nth(1) == &TokenKind::ColonColon => {
                return Err(self.reserved("a declaration", kw));
            }
            _ => self.expr_stmt(mutable.take())?,
        };
        self.stray_mut(mutable, MUT_ON_ASSIGNMENT);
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

    /// `fail "reason"` or a bare `fail`, the keyword `fail` was (reference §4.9). It is an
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
                        "write fail(`…`), its `)` on the line after the closing backtick".to_owned()
                    }
                    _ => format!("write fail({})", &self.src[lit.span.start..lit.span.end]),
                };
                let span = lit.span;
                let arg = Arg {
                    name: None,
                    mutable: None,
                    value: Expr::new(ExprKind::Str(lit), span),
                    span,
                    trivia: Trivia::NONE,
                    pipe: None,
                };
                (vec![arg], hint)
            }
            _ => (Vec::new(), "write fail()".to_owned()),
        };
        let span = self.since(word.start);
        self.diags
            .push(Diagnostic::error(span, "`fail` is a call, not a keyword").hint(hint));
        let callee = Expr::new(ExprKind::Name("fail".to_owned()), word);
        StmtKind::Expr(Expr::new(
            ExprKind::Call {
                callee: Box::new(callee),
                args,
            },
            span,
        ))
    }

    /// An expression statement, `:=`, a typed local, an assignment or a destructuring,
    /// after the `mut` of a local, if one is written. Where no local is declared the `mut`
    /// is reported.
    fn expr_stmt(&mut self, mutable: Option<Span>) -> PResult<StmtKind> {
        let target = self.expr()?;
        if self.at(&TokenKind::Comma) {
            return self.destructure(mutable, target);
        }
        if let (ExprKind::Name(_), TokenKind::Colon) = (&target.kind, self.peek_kind()) {
            return self.typed_local(mutable, target);
        }
        let op = match self.peek_kind() {
            TokenKind::ColonEq => None,
            TokenKind::Eq => Some(AssignOp::Set),
            TokenKind::OpEq(op) => Some(AssignOp::Compound {
                op: *op,
                span: self.peek().span,
            }),
            _ => {
                self.stray_mut(mutable, MUT_ON_ASSIGNMENT);
                return Ok(StmtKind::Expr(target));
            }
        };
        self.bump();
        if op.is_none() && self.at_agent_block() {
            self.stray_mut(mutable, MUT_ON_ASSIGNMENT);
            return self.agent_block_local(target);
        }
        let value = match op {
            None | Some(AssignOp::Set) => self.assigned()?,
            Some(_) => self.expr()?,
        };
        match op {
            None => {
                let name = self.plain_name(target)?;
                let mutable = self.binding_mut(mutable, &name);
                Ok(StmtKind::Let {
                    mutable,
                    name,
                    ty: None,
                    value,
                })
            }
            Some(op) => {
                self.stray_mut(mutable, MUT_ON_ASSIGNMENT);
                Ok(StmtKind::Assign {
                    target: self.place_target(target)?,
                    op,
                    value,
                })
            }
        }
    }

    /// The `mut` of the local `name`, which `_` binds nothing for: reported and dropped.
    fn binding_mut(&mut self, mutable: Option<Span>, name: &Ident) -> Option<Span> {
        if name.name == "_" {
            self.stray_mut(mutable, MUT_ON_DISCARD);
            return None;
        }
        mutable
    }

    /// Whether the value here is an agent's block, `agent(claude) { … }`: the word `agent`
    /// before its `(`, which no call of a value spells, as `agent` names nothing (§2.5).
    fn at_agent_block(&self) -> bool {
        matches!(self.peek_kind(), TokenKind::Ident(word) if word == "agent")
            && self.nth(1) == &TokenKind::LParen
    }

    /// `name := agent(kind) -> T { … }`, an agent's block written as a local's value, at the
    /// `agent` after the `:=` (§4.4, §9.1). It is declared as a local definition, flagged
    /// with its `:=`, so the checker refuses it once with the call to write and what uses the
    /// local reads its agent.
    fn agent_block_local(&mut self, target: Expr) -> PResult<StmtKind> {
        let name = self.plain_name(target)?;
        let mut def = self.definition(&name.name, DefKind::Agent)?;
        def.colon_eq = true;
        Ok(StmtKind::Decl(Box::new(Decl {
            span: self.since(name.span.start),
            name,
            value: DeclValue::Def(def),
            trivia: Trivia::NONE,
            description: None,
        })))
    }

    /// `name: T = value` (§7.2), at the `:` after `target`, a plain name.
    fn typed_local(&mut self, mutable: Option<Span>, target: Expr) -> PResult<StmtKind> {
        let name = self.plain_name(target)?;
        let mutable = self.binding_mut(mutable, &name);
        self.bump();
        let ty = self.ty(Some(&name.name))?;
        if self.eat(&TokenKind::Eq).is_none() {
            let hint = "a local needs a value: write `name: T = value`";
            return Err(self.expected_hint("`=` and the local's value", hint.to_owned()));
        }
        let value = self.assigned()?;
        Ok(StmtKind::Let {
            mutable,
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

    /// `a, mut b := value` or `a, b = value` (§7.2, §7.3), at the `,` after the first
    /// target, whose `mut` is `mutable`. A `mut` in an assignment is reported.
    fn destructure(&mut self, mutable: Option<Span>, first: Expr) -> PResult<StmtKind> {
        let mut targets = vec![first];
        let mut muts = vec![mutable];
        while self.eat(&TokenKind::Comma).is_some() {
            muts.push(self.eat_mut());
            targets.push(self.expr()?);
        }
        let declares = match self.peek_kind() {
            TokenKind::ColonEq => true,
            TokenKind::Eq => false,
            _ => {
                let hint = "declare the names with `:=`, or assign them with `=`";
                return Err(self.expected_hint("`:=` or `=` after the names", hint.to_owned()));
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
                .zip(muts)
                .map(|(target, mutable)| {
                    let name = self.plain_name(target)?;
                    let mutable = self.binding_mut(mutable, &name);
                    Ok(LetName { mutable, name })
                })
                .collect::<PResult<_>>()?;
            Ok(StmtKind::LetMany { names, value })
        } else {
            for mutable in muts {
                self.stray_mut(mutable, MUT_ON_ASSIGNMENT);
            }
            let targets = targets
                .into_iter()
                .map(|target| self.place_target(target))
                .collect::<PResult<_>>()?;
            Ok(StmtKind::AssignMany { targets, value })
        }
    }

    /// The right side of a `:=`, `=` or `return`: a `$` command (§7.11), or an
    /// expression, where a `proc` first takes the whole list of return types up to its `{`.
    fn assigned(&mut self) -> PResult<Expr> {
        if !matches!(
            self.peek_kind(),
            TokenKind::Shell(_) | TokenKind::ShellOptions(_)
        ) {
            if self.at_kw(Keyword::Proc) {
                self.list_rets_at = Some(self.peek().span.start);
            }
            let expr = self.expr();
            self.list_rets_at = None;
            return expr;
        }
        let line = self.shell_line();
        let span = line.command.span;
        Ok(Expr::new(ExprKind::Shell(line), span))
    }

    /// A `$` line (§7.11): the options of its `$(…)`, if it has one, and its command, whose
    /// span then starts at the `$`.
    fn shell_line(&mut self) -> ShellLine {
        let (opts, start) = match self.peek_kind() {
            TokenKind::ShellOptions(_) => {
                let start = self.peek().span.start;
                (self.shell_options(), Some(start))
            }
            _ => (Vec::new(), None),
        };
        let quotes = self.dollar_places();
        let mut command = self.str_lit();
        if let Some(start) = start {
            command.span = Span::new(start, command.span.end);
        }
        ShellLine {
            opts,
            command,
            quotes,
        }
    }

    /// The quote each `#{…}` of the `$` command here stands in (§7.11), `None` for one whose
    /// place the shell's reading leaves open, which is reported. An unterminated one is the
    /// lexer's error alone.
    fn dollar_places(&mut self) -> Vec<Option<Quote>> {
        let TokenKind::Shell(segments) = self.peek_kind() else {
            return Vec::new();
        };
        let spans: Vec<Span> = segments
            .iter()
            .filter_map(|segment| match segment {
                Segment::Interp(interp) => Some(interp.span),
                Segment::Text(_) => None,
            })
            .collect();
        let places = dollar::places(segments.iter().map(dollar::Piece::from));
        let mut quotes = Vec::with_capacity(spans.len());
        for (place, span) in places.into_iter().zip(spans) {
            quotes.push(place.ok());
            let Err(refusal) = place else {
                continue;
            };
            if self.broken.iter().any(|b| b.start == span.start) {
                continue;
            }
            let written = snippet(&self.src[span.start..span.end]);
            self.diags.push(
                Diagnostic::error(
                    span,
                    format!(
                        "a `$` line cannot tell how to quote {written} {}",
                        refusal.place()
                    ),
                )
                .hint(refusal.hint(&written)),
            );
        }
        quotes
    }

    /// The options of the `$(…)` here, read as a call's arguments are (§7.11), each bound to
    /// `sh`'s parameter of its name by the checker. A `$()` that sets none is reported; an
    /// unterminated one is the lexer's error alone, and sets none.
    fn shell_options(&mut self) -> Vec<Arg> {
        let token = self.bump_token();
        let TokenKind::ShellOptions(options) = token.kind else {
            unreachable!("shell_options at {:?}", token.kind)
        };
        let span = token.span;
        let unterminated = Span::new(span.start, span.start + 2);
        if self.broken.contains(&unterminated) {
            return Vec::new();
        }
        if options.tokens.is_empty() {
            self.diags.push(
                Diagnostic::error(span, "`$()` sets no option")
                    .hint("write `$ …`, or name an option, as in `$(timeout=1h) make`"),
            );
            return Vec::new();
        }
        // Its `)` closes the list, and the end follows it.
        let mut tokens = options.tokens;
        tokens.push(Token {
            kind: TokenKind::RParen,
            span: Span::new(span.end - 1, span.end),
        });
        tokens.push(Token {
            kind: TokenKind::Eof,
            span: Span::new(span.end, span.end),
        });
        let mut inner = Parser::new(
            self.src,
            tokens,
            self.broken,
            self.depth,
            false,
            self.agents,
        );
        inner.too_deep = self.too_deep;
        let open = Span::new(span.start + 1, span.start + 2);
        let opts = inner.comma_list(open, Noun::Args, Self::arg);
        self.diags.append(&mut inner.diags);
        self.too_deep = inner.too_deep;
        opts
    }

    /// The name a `:=` declares, which must be a plain one.
    fn plain_name(&mut self, target: Expr) -> PResult<Ident> {
        if let ExprKind::Name(name) = target.kind {
            Ok(Ident {
                name,
                span: target.span,
            })
        } else {
            self.diags.push(
                Diagnostic::error(target.span, "`:=` declares a plain name")
                    .hint("assign into a field or index with `=`"),
            );
            Err(Bail)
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

    /// Whether the `if` head here is `pattern :=`, the form that tests one pattern (§4.5):
    /// an optional `mut`, a name, an optional balanced `( … )` of places, then `:=`. A
    /// plain condition never starts so, as `:=` does not follow an expression there.
    fn at_pattern_head(&self) -> bool {
        let mut i = self.index(0);
        if self.tokens[i].kind == TokenKind::Kw(Keyword::Mut) {
            i += 1;
        }
        if !matches!(
            self.tokens.get(i).map(|t| &t.kind),
            Some(TokenKind::Ident(_))
        ) {
            return false;
        }
        i += 1;
        if self.tokens.get(i).map(|t| &t.kind) == Some(&TokenKind::LParen) {
            match self.closers[i] {
                usize::MAX => return false,
                close => i = close + 1,
            }
        }
        self.tokens.get(i).map(|t| &t.kind) == Some(&TokenKind::ColonEq)
    }

    /// `if cond { } [else if … | else { }]`, or `if pattern := value { } …`, whose block
    /// runs when the pattern takes the value and binds its names (§4.5).
    fn if_stmt(&mut self) -> PResult<IfStmt> {
        let start = self.bump().start;
        let pattern = if self.at_pattern_head() {
            let pattern = self.pattern()?;
            self.expect(&TokenKind::ColonEq, "`:=` after the pattern")?;
            self.every_case_if(&pattern);
            Some(pattern)
        } else {
            None
        };
        let cond = self.with_head(true, Self::expr)?;
        let then = self.block()?;
        let follows = self.at_else();
        if matches!(follows, Follows::Else) {
            self.bump();
        }
        let else_ = match follows {
            Follows::Nothing => None,
            Follows::Else if !self.at_kw(Keyword::If) => Some(Else::Block(self.block()?)),
            // An `elif` reads as `else if`, standing for the `if`, so the branch is still
            // checked.
            Follows::Else | Follows::Elif => {
                self.enter()?;
                let nested = self.if_stmt();
                self.leave();
                Some(Else::If(Box::new(nested?)))
            }
        };
        Ok(IfStmt {
            cond,
            pattern,
            then,
            else_,
            span: self.since(start),
        })
    }

    /// Reports a head `pattern` that takes every case, `_` or `mut name`: the `if` would
    /// always run, so it is no test (§4.5). Parsing goes on with it.
    fn every_case_if(&mut self, pattern: &Pattern) {
        let diag = match &pattern.kind {
            PatternKind::Any => {
                Diagnostic::error(pattern.span, "_ takes every case, so this if always runs")
                    .hint("drop the if and keep its block")
            }
            PatternKind::Bind(place) => {
                let name = place.name().map_or("_", |name| name.name.as_str());
                Diagnostic::error(
                    pattern.span,
                    format!("mut {name} takes every case, so this if always runs"),
                )
                .hint(format!("drop the if and bind it: mut {name} := <value>"))
            }
            PatternKind::Member { .. } | PatternKind::Error => return,
        };
        self.diags.push(diag);
    }

    /// `with scope { }`.
    fn with(&mut self) -> PResult<WithExpr> {
        self.bump();
        let scope = self.with_head(true, Self::expr)?;
        let body = self.block()?;
        Ok(WithExpr { scope, body })
    }

    /// `jailed NAME { }` (§8.2): NAME is a name, or a package's name and a `.name` of it.
    fn jailed(&mut self) -> PResult<JailedExpr> {
        self.bump();
        let first = self.jail_name()?;
        let mut jail = Expr::new(ExprKind::Name(first.name), first.span);
        if self.peek_kind() == &TokenKind::Dot {
            self.bump();
            let member = self.jail_name()?;
            let span = self.since(jail.span.start);
            jail = Expr::new(
                ExprKind::Field {
                    base: Box::new(jail),
                    member: Member::Name(member),
                },
                span,
            );
        }
        let body = self.block()?;
        Ok(JailedExpr { jail, body })
    }

    /// A name of the jail after `jailed`, or after the `.` that follows a package's.
    fn jail_name(&mut self) -> PResult<Ident> {
        let what = "a jail's name after `jailed`";
        match self.peek_kind() {
            TokenKind::Ident(_) | TokenKind::Kw(_) => self.ident(what),
            _ => Err(self.expected_hint(
                what,
                "name a declared jail, as in jailed work_jail { … }".to_owned(),
            )),
        }
    }

    /// Whether the `match` here starts a match statement (§7.12): no `::`, `:=`, `=`,
    /// `:`, `,`, `.`, `+=` or `-=` follows it, which would make it a name. `match` is
    /// reserved, so such a line goes on to the resolver's reserved-word error, and
    /// the word stays free as a setting's key and a member after a dot.
    fn at_match(&self) -> bool {
        !matches!(
            self.nth(1),
            TokenKind::ColonColon
                | TokenKind::ColonEq
                | TokenKind::Eq
                | TokenKind::Colon
                | TokenKind::Comma
                | TokenKind::Dot
                | TokenKind::OpEq(_)
        )
    }

    /// `match value { pattern => statement … }`, its arms one per line or separated by
    /// `;`.
    fn match_stmt(&mut self) -> PResult<MatchStmt> {
        let start = self.bump().start;
        let value = self.with_head(true, Self::expr)?;
        if !self.at(&TokenKind::LBrace) {
            return Err(self.expected("`{` and the match's arms"));
        }
        self.enter()?;
        let open = self.bump();
        let (arms, _) = self.braced(open, "match arms", |p| {
            let start = p.peek().span.start;
            Ok(p.arm().unwrap_or_else(|Bail| {
                // A broken arm keeps its place, so the match is not also missing its case.
                p.skip_to(|kind| matches!(kind, TokenKind::Newline | TokenKind::Semi));
                let span = p.since(start);
                let block = Block {
                    stmts: Vec::new(),
                    span,
                    closed: true,
                    end: Trivia::NONE,
                };
                MatchArm {
                    pattern: Pattern {
                        kind: PatternKind::Error,
                        span,
                    },
                    guard: None,
                    body: Stmt::new(StmtKind::Block(block), span),
                    span,
                    trivia: Trivia::NONE,
                }
            }))
        });
        self.leave();
        Ok(MatchStmt {
            value,
            arms,
            span: self.since(start),
            end: Trivia::NONE,
        })
    }

    /// `pattern => statement`. A `=>` that ends its line takes its one statement from the
    /// very next line (§4.14), whatever it is, and the arm after it starts at the next
    /// pattern; a blank line, a comment line, a `}` or the end of the file after the
    /// `=>` is an error at the `=>`. A `|` before the pattern, as other languages write
    /// an arm, is reported, and the arm read on without it, so nothing cascades.
    fn arm(&mut self) -> PResult<MatchArm> {
        let bar = self.eat(&TokenKind::Pipe);
        let start = self.peek().span.start;
        let pattern = self.pattern()?;
        let guard = if self.at_kw(Keyword::If) {
            self.bump();
            Some(self.expr()?)
        } else {
            None
        };
        let Some(arrow) = self.eat(&TokenKind::FatArrow) else {
            let hint = "an arm is <pattern> => <statement>".to_owned();
            let what = if guard.is_some() {
                "`=>` after the guard"
            } else {
                "`=>` after the pattern"
            };
            return Err(self.expected_hint(what, hint));
        };
        self.arm_break(arrow)?;
        let mut body = self.stmt()?;
        // A declaration is scoped to a block (§4.4), so one standing alone as the arm's
        // statement reads as one in braces.
        if matches!(body.kind, StmtKind::Decl(_)) {
            let span = body.span;
            let block = Block {
                stmts: vec![body],
                span,
                closed: true,
                end: Trivia::NONE,
            };
            body = Stmt::new(StmtKind::Block(block), span);
        }
        let span = self.since(start);
        if let Some(bar) = bar {
            let arm = snippet(&self.src[span.start..span.end]);
            self.diags.push(
                Diagnostic::error(bar, "unexpected `|` before a match arm")
                    .hint(format!("write the arm without it: {arm}")),
            );
        }
        Ok(MatchArm {
            pattern,
            guard,
            body,
            span,
            trivia: Trivia::NONE,
        })
    }

    /// What follows an arm's `=>` at `arrow`, read from the source between it and the next
    /// token that is not a line break. No line break there leaves the arm's statement on
    /// the `=>`'s line. Exactly one is stepped over, so the statement is the next line's.
    /// A line break inside a `/* */` is not counted, but a `/* */` that spans lines ends
    /// the line where it closes (§2.3), so `=> /* a⏎ b */ v` has `v` on the next line.
    /// A `}` or the end of the file next, or a blank line between, is reported at the
    /// `=>` and bails, without reading on, since the next line may be the next arm. A
    /// comment line between is reported too, but the line break is stepped over and the
    /// value read, so nothing cascades.
    fn arm_break(&mut self, arrow: Span) -> PResult<()> {
        let next = (self.pos..self.tokens.len())
            .find(|&i| self.tokens[i].kind != TokenKind::Newline)
            .unwrap_or(self.tokens.len() - 1);
        let token = &self.tokens[next];
        let gap = &self.src[arrow.end..token.span.start.max(arrow.end)];
        let lines = gap_lines(gap);
        let breaks = lines.len() - 1;
        if breaks == 0 {
            return Ok(());
        }
        let found = if matches!(token.kind, TokenKind::RBrace | TokenKind::Eof) {
            Some(self.describe(token))
        } else if breaks > 1 {
            // The lines between the `=>`'s own and the value's, whose last is its indent.
            if lines[1..breaks].iter().any(|line| line.trim().is_empty()) {
                Some("a blank line".to_owned())
            } else {
                Some("a comment line".to_owned())
            }
        } else {
            None
        };
        if let Some(found) = &found {
            self.diags.push(
                Diagnostic::error(
                    arrow,
                    format!("expected the arm's statement after `=>`, found {found}"),
                )
                .hint(
                    "a line ending in `=>` takes its statement from the next line: write it \
                     there, or on the `=>`'s line",
                ),
            );
            if found != "a comment line" {
                return Err(Bail);
            }
        }
        if self.tokens[self.pos].kind == TokenKind::Newline {
            self.advance();
        }
        Ok(())
    }

    /// A match arm's pattern: `Member`, `Member(name, …)` with `_` for any place and a
    /// literal for one the arm takes only when it equals it, `_`, or `mut name`, which
    /// binds the whole value. A bare `name` reads as a member here; the resolver finds it
    /// binds the whole value when it is the last arm's and names no member (§4.14).
    fn pattern(&mut self) -> PResult<Pattern> {
        let start = self.peek().span.start;
        let mutable = if self.at_kw(Keyword::Mut) {
            self.eat_binding_mut()
        } else {
            None
        };
        let kind = match self.peek_kind() {
            TokenKind::Ident(word) if word == "_" => {
                self.bump();
                PatternKind::Any
            }
            TokenKind::Ident(_) => {
                let name = self.ident("a member name")?;
                match self.eat(&TokenKind::LParen) {
                    None => match mutable {
                        Some(mutable) => PatternKind::Bind(PatternPlace {
                            mutable: Some(mutable),
                            span: name.span,
                            kind: PlaceKind::Bind(name),
                            trivia: Trivia::NONE,
                        }),
                        None => PatternKind::Member { name, places: None },
                    },
                    Some(open) => {
                        self.stray_mut(mutable, MUT_ON_MEMBER);
                        match self.pattern_places(open) {
                            Some(places) => PatternKind::Member {
                                name,
                                places: Some(places),
                            },
                            None => PatternKind::Error,
                        }
                    }
                }
            }
            _ => {
                let hint = "an arm is <pattern> => <statement>".to_owned();
                return Err(self.expected_hint(PATTERN, hint));
            }
        };
        Ok(Pattern {
            kind,
            span: self.since(start),
        })
    }

    /// The places of a member pattern, `(name, _, …)`, after its `(` at `open`; `None`
    /// when one could not be read, which is reported, so the arm stands for every case
    /// and its count is not also judged.
    fn pattern_places(&mut self, open: Span) -> Option<Vec<PatternPlace>> {
        let (places, whole) = self.comma_items(open, Noun::Places, |p| {
            let mutable = p.eat_binding_mut();
            if p.at_literal_place() {
                return p.literal_place(mutable);
            }
            let place = p.ident(PLACE)?;
            Ok(PatternPlace {
                mutable,
                span: place.span,
                kind: if place.name == "_" {
                    PlaceKind::Skip
                } else {
                    PlaceKind::Bind(place)
                },
                trivia: Trivia::NONE,
            })
        });
        whole.then_some(places)
    }

    /// Whether a literal starts here, where a place is read: a string, an int, `true`,
    /// `false`, `nil`, a list or a map.
    fn at_literal_place(&self) -> bool {
        matches!(
            self.peek_kind(),
            TokenKind::Str(_)
                | TokenKind::Fenced(_)
                | TokenKind::Int(_)
                | TokenKind::Kw(Keyword::True | Keyword::False | Keyword::Nil)
                | TokenKind::LBracket
                | TokenKind::LBrace
        )
    }

    /// A literal place, `mutable` the `mut` written before it. A list or map with items,
    /// and a string that interpolates, are reported: a place holds no more than the
    /// literal that equals what a member carries.
    fn literal_place(&mut self, mutable: Option<Span>) -> PResult<PatternPlace> {
        self.stray_mut(mutable, MUT_ON_LITERAL);
        let value = self.primary()?;
        let refused = match &value.kind {
            ExprKind::List(items) if !items.is_empty() => {
                Some("a list place is the empty list [ ]")
            }
            ExprKind::Map(entries) if !entries.is_empty() => {
                Some("a map place is the empty map { }")
            }
            ExprKind::Str(lit) if lit.plain().is_none() => Some("a literal place holds no #{…}"),
            _ => None,
        };
        if let Some(message) = refused {
            self.diags.push(
                Diagnostic::error(value.span, message).hint("bind it and test it in the arm"),
            );
        }
        Ok(PatternPlace {
            mutable: None,
            span: value.span,
            kind: PlaceKind::Literal(value),
            trivia: Trivia::NONE,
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
                "write `} else if … {` on the closing brace's line".to_owned(),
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
    fn parallel(&mut self) -> PResult<ParallelExpr> {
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
        Ok(ParallelExpr { max, body })
    }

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
        let mutable = self.eat_mut();
        let local = match (self.peek_kind(), self.nth(1)) {
            (TokenKind::Ident(name), TokenKind::Eq | TokenKind::ColonEq) => {
                Some(Case::Lower.fix(name).unwrap_or_else(|| name.clone()))
            }
            _ => None,
        };
        let mark = self.diags.len();
        let stmt = match self.expr_stmt(None) {
            Ok(StmtKind::Let {
                name, ty, value, ..
            }) => Some(StmtKind::Let {
                mutable,
                name,
                ty,
                value,
            }),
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
                mutable,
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
            _ => "…".to_owned(),
        };
        let mut_ = if mutable.is_some() { "mut " } else { "" };
        let fix = match local {
            Some(local) => format!("{mut_}{local} := {value}"),
            None => format!("{mut_}name := value"),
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
        // A constant takes no `mut`.
        self.eat_mut();
        let TokenKind::Ident(name) = self.bump_token().kind else {
            unreachable!("the caller saw a name after the keyword");
        };
        let constant = Case::Upper.fix(&name).unwrap_or(name);
        let mut value = "…".to_owned();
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

    fn expr(&mut self) -> PResult<Expr> {
        self.enter()?;
        let expr = self.binary(1).and_then(|expr| self.arrow(expr));
        self.leave();
        expr
    }

    /// `agent <- prompt` after `agent`: an agent is asked with its prompt (§7.3), so the
    /// arrow is reported with the call it means as its hint, and the whole stands as one
    /// error. A part that runs over lines shows as `…`; a prompt that does not parse, as
    /// `prompt`, beside its own error.
    fn arrow(&mut self, agent: Expr) -> PResult<Expr> {
        let Some(arrow) = self.eat(&TokenKind::LArrow) else {
            return Ok(agent);
        };
        let prompt = self.expr();
        let shown = |span: Span| {
            let text = &self.src[span.start..span.end];
            if text.contains('\n') {
                "…"
            } else {
                text
            }
        };
        let said = prompt
            .as_ref()
            .map_or("prompt", |prompt| shown(prompt.span));
        let diag = Diagnostic::error(arrow, "unexpected `<-`").hint(format!(
            "an agent is asked with its prompt: ask {}({said})",
            shown(agent.span)
        ));
        self.diags.push(diag);
        let prompt = prompt?;
        Ok(Expr::new(
            ExprKind::Error,
            Span::new(agent.span.start, prompt.span.end),
        ))
    }

    /// The infix levels from `min` up, by precedence climbing; each level folds
    /// left, and a second comparison in a row is reported.
    fn binary(&mut self, min: u8) -> PResult<Expr> {
        let mut lhs = self.unary()?;
        let mut folds = 0;
        let result = loop {
            let Some((op, prec)) = infix_op(self.peek_kind()) else {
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
            lhs = match op {
                Infix::Binary(op) => fold(lhs, op, op_span, rhs),
                Infix::Pipe => self.pipe(lhs, op_span, rhs),
            };
            if prec != COMPARISON || !matches!(infix_op(self.peek_kind()), Some((_, COMPARISON))) {
                continue;
            }
            // `a < b < c`: fold the rest of the chain, then report it once.
            while let Some((Infix::Binary(op), COMPARISON)) = infix_op(self.peek_kind()) {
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

    /// `value |> rhs`, its `|>` at `op_span` (§6.8): the call `rhs` with `value` in front of
    /// the arguments it writes, or `rhs(value)` when `rhs` is a name path. Any other right
    /// side is reported, and the whole stands as one error; so does one that failed to
    /// parse, its own error already reported.
    fn pipe(&mut self, value: Expr, op_span: Span, rhs: Expr) -> Expr {
        let span = Span::new(value.span.start, rhs.span.end);
        let piped = Arg {
            name: None,
            mutable: None,
            span: value.span,
            value,
            trivia: Trivia::NONE,
            pipe: Some(op_span),
        };
        let kind = if name_path(&rhs) {
            ExprKind::Call {
                callee: Box::new(rhs),
                args: vec![piped],
            }
        } else {
            match rhs.kind {
                ExprKind::Call { callee, mut args } => {
                    args.insert(0, piped);
                    ExprKind::Call { callee, args }
                }
                ExprKind::Error => ExprKind::Error,
                _ => {
                    self.diags.push(
                        Diagnostic::error(rhs.span, "right side of |> is not a call")
                            .hint("write a name or a call after `|>`: `x |> f` or `x |> f(a)`"),
                    );
                    ExprKind::Error
                }
            }
        };
        Expr::new(kind, span)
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
        let base = self.primary()?;
        self.postfix_run(base, false)
    }

    /// `ask` and the call it stands before (§7.3): the keyword, then a primary and its
    /// postfix run up to and including its first `( … )`, so the `.field`, `[i]`, `??` and
    /// `|>` after the call apply to the asked result and not to the call. A run that holds
    /// no call is read to its end, and the checker reports the `ask` before it.
    fn ask(&mut self) -> PResult<Expr> {
        // `ask := 1`, `ask: int = 1` and `ask = 1` name a local `ask`, which a keyword cannot be.
        if matches!(
            self.nth(1),
            TokenKind::ColonEq | TokenKind::Colon | TokenKind::Eq
        ) {
            return Err(self.reserved("a name", Keyword::Ask));
        }
        let start = self.bump().start;
        self.enter()?;
        let base = self.primary();
        let call = base.and_then(|base| self.postfix_run(base, true));
        self.leave();
        let call = call?;
        let span = Span::new(start, call.span.end);
        Ok(Expr::new(ExprKind::Ask(Box::new(call)), span))
    }

    /// The run of `.name`, `.N`, `[index]` and `(args)` after `expr`, which a struct literal
    /// may join. With `stop_after_call`, the run ends after its first call's argument list.
    fn postfix_run(&mut self, mut expr: Expr, stop_after_call: bool) -> PResult<Expr> {
        let mut folds = 0;
        let result = loop {
            let literal = self.at(&TokenKind::LBrace) && self.at_struct_lit(&expr);
            if literal && self.settings_body_follows() {
                match self.body_in_code(&expr) {
                    Ok(error) => {
                        expr = error;
                        continue;
                    }
                    Err(bail) => break Err(bail),
                }
            }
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
                // `Bag[int]{ … }`: a struct's types, then its literal (§5.8).
                TokenKind::LBracket if self.literal_types_follow(&expr, token.span) => {
                    let mut types = Vec::new();
                    let read = loop {
                        match self.ty(None) {
                            Ok(ty) => types.push(ty),
                            Err(bail) => break Err(bail),
                        }
                        if self.eat(&TokenKind::Comma).is_none() {
                            break self.expect(&TokenKind::RBracket, "`,` or `]`");
                        }
                    };
                    if let Err(bail) = read {
                        break Err(bail);
                    }
                    let brace = self.bump();
                    let name = Box::new(into_qname(expr).expect("a struct literal follows a name"));
                    self.map_depth += 1;
                    let fields = self.comma_list(brace, Noun::Fields, Self::field_init);
                    self.map_depth -= 1;
                    ExprKind::StructLit {
                        name,
                        types,
                        fields,
                    }
                }
                TokenKind::LBracket if agent_member(&expr) => ExprKind::Index {
                    base: Box::new(expr),
                    index: Box::new(self.reply_index(token.span)),
                },
                TokenKind::LBracket if qname_len(&expr).is_some() && self.call_follows() => {
                    ExprKind::Index {
                        base: Box::new(expr),
                        index: Box::new(self.call_index(token.span)),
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
                    ExprKind::StructLit {
                        name,
                        types: Vec::new(),
                        fields,
                    }
                }
                _ => {
                    let args = self.comma_list(token.span, Noun::Args, Self::arg);
                    ExprKind::Call {
                        callee: Box::new(expr),
                        args,
                    }
                }
            };
            let called = matches!(kind, ExprKind::Call { .. });
            expr = Expr::new(kind, self.since(start));
            if stop_after_call && called {
                break Ok(expr);
            }
        };
        self.depth -= folds;
        result
    }

    /// Whether the `{` here, which opens a struct literal, holds a settings body instead:
    /// its first name is followed, on its line, by a value, `key "DEV"`. `[`, `(` and `-`
    /// count only when set apart from the name, so `Repo{ xs[0] }` and `Repo{ cfg.path }`
    /// stay fields written alone. `proc` is no value, as in a setting's own body.
    fn settings_body_follows(&self) -> bool {
        let i = self.inside_brace(self.index(0));
        let (Some(name), Some(next)) = (self.tokens.get(i), self.tokens.get(i + 1)) else {
            return false;
        };
        if !matches!(name.kind, TokenKind::Ident(_)) {
            return false;
        }
        match next.kind {
            TokenKind::LBracket | TokenKind::LParen | TokenKind::Minus => {
                next.span.start > name.span.end
            }
            _ => starts_value(&next.kind),
        }
    }

    /// A settings body written after a struct's name `name` outside the top level: read
    /// as a body, reported with the literal that writes it, and given as an `Error`.
    fn body_in_code(&mut self, name: &Expr) -> PResult<Expr> {
        let src = self.src;
        let written = &src[name.span.start..name.span.end];
        let map_depth = std::mem::take(&mut self.map_depth);
        let body = self.body();
        self.map_depth = map_depth;
        let body = body?;
        self.diags.push(
            Diagnostic::error(Span::new(name.span.start, body.span.end), BODY_AT_TOP_LEVEL)
                .hint(struct_literal_hint(written, &body, src)),
        );
        Ok(Expr::new(ExprKind::Error, self.since(name.span.start)))
    }

    /// Whether the `[` here, at `open`, after `expr` holds a struct's types before its
    /// literal, `Bag[int]{ items: [ ] }` (§5.8): `expr` is a name or qualified name whose last
    /// segment is type-like, and the `{` after the matching `]`, on the same line, opens a
    /// struct literal as [`struct_lit_at`](Self::struct_lit_at) reads one.
    fn literal_types_follow(&self, expr: &Expr, open: Span) -> bool {
        let last = match &expr.kind {
            ExprKind::Name(name) => name,
            ExprKind::Field {
                member: Member::Name(member),
                ..
            } => &member.name,
            _ => return false,
        };
        if qname_len(expr).is_none() || !type_like(last) || enum_member_name(expr) {
            return false;
        }
        let close = self.closers[self.pos - 1];
        let Some(brace) = close.checked_add(1).filter(|&at| at < self.tokens.len()) else {
            return false;
        };
        self.tokens[brace].kind == TokenKind::LBrace
            && !self.src[open.start..self.tokens[brace].span.start].contains('\n')
            && self.struct_lit_at(brace, self.tokens[close].span.end, last)
    }

    /// Whether the `{` here, after `expr`, opens a struct literal (see the module docs):
    /// as [`struct_lit_at`](Self::struct_lit_at) reads it, or any name after the `{` when
    /// `expr`'s last segment is type-like, since a type's name is never a value whose block
    /// could follow. A member of an enum, `time.Weekday.Mon`, is no struct's name: its `{`
    /// opens a block.
    fn at_struct_lit(&self, expr: &Expr) -> bool {
        if qname_len(expr).is_none() || enum_member_name(expr) {
            return false;
        }
        let last = match &expr.kind {
            ExprKind::Name(name) => name,
            ExprKind::Field {
                member: Member::Name(member),
                ..
            } => &member.name,
            _ => return false,
        };
        let at = self.index(0);
        let brace = self.tokens[at].span;
        if self.src[expr.span.end..brace.start].contains('\n') {
            return false;
        }
        if self.in_head {
            // A head's `{` opens its block, which may start with a name: only `IDENT :`, a
            // touching `{}` or several fields written alone, `{ a, b }`, make a literal, as
            // `if p == Point{ x: 1 } {` does.
            let i = self.inside_brace(at);
            return match (
                &self.tokens[i].kind,
                self.tokens.get(i + 1).map(|t| &t.kind),
            ) {
                (TokenKind::Ident(_), Some(TokenKind::Colon)) => !self.typed_local_at(i),
                (TokenKind::Ident(_), Some(TokenKind::Comma)) => self.fields_alone_at(i),
                (TokenKind::RBrace, _) => brace.start == expr.span.end,
                _ => false,
            };
        }
        self.struct_lit_at(at, expr.span.end, last)
            || type_like(last)
                && matches!(self.tokens[self.inside_brace(at)].kind, TokenKind::Ident(_))
    }

    /// Whether the `{` at token `brace`, on the line of a name ending at `name_end` whose
    /// last segment is `last`, opens a struct literal by what follows it: `IDENT :` that
    /// is not a typed local; a name followed by `,` or `}`, a field written alone, when
    /// `last` is type-like; or a `}` when the `{` touches the name.
    fn struct_lit_at(&self, brace: usize, name_end: usize, last: &str) -> bool {
        let i = self.inside_brace(brace);
        match (
            &self.tokens[i].kind,
            self.tokens.get(i + 1).map(|t| &t.kind),
        ) {
            (TokenKind::Ident(_), Some(TokenKind::Colon)) => !self.typed_local_at(i),
            (TokenKind::Ident(_), Some(TokenKind::Comma | TokenKind::RBrace)) => type_like(last),
            (TokenKind::RBrace, _) => self.tokens[brace].span.start == name_end,
            _ => false,
        }
    }

    /// Whether the tokens from `at`, the first inside a `{`, are two or more names apart by
    /// `,`, each of which may be written with a `name:` value after the first, and then the
    /// `}`: the fields of a literal, some written alone, where a block of statements has no
    /// such line.
    fn fields_alone_at(&self, at: usize) -> bool {
        let mut i = at;
        let mut names = 0;
        loop {
            while self.tokens[i].kind == TokenKind::Newline {
                i += 1;
            }
            match (
                &self.tokens[i].kind,
                self.tokens.get(i + 1).map(|t| &t.kind),
            ) {
                (TokenKind::Ident(_), Some(TokenKind::Comma)) => {
                    names += 1;
                    i += 2;
                }
                (TokenKind::Ident(_), Some(TokenKind::RBrace | TokenKind::Colon)) => {
                    return names > 0
                }
                (TokenKind::RBrace, _) => return names > 1,
                _ => return false,
            }
        }
    }

    /// Runs `read` with [`in_head`](Parser::in_head) set to `on`, and puts it back.
    fn with_head<T>(&mut self, on: bool, read: impl FnOnce(&mut Self) -> T) -> T {
        let saved = std::mem::replace(&mut self.in_head, on);
        let out = read(self);
        self.in_head = saved;
        out
    }

    /// The index of the first token after the `{` at token `brace`, past line breaks.
    fn inside_brace(&self, brace: usize) -> usize {
        let mut i = brace + 1;
        while self.tokens[i].kind == TokenKind::Newline {
            i += 1;
        }
        i
    }

    /// `field: value`, or `field` alone, which fills the field from the name in scope
    /// (§5.8), in a struct literal. A `:` or value that fails to parse is skipped and an
    /// `Error` value stands in, so the field keeps its place and the literal is not also
    /// missing it.
    fn field_init(&mut self) -> PResult<FieldInit> {
        match (self.peek_kind(), self.nth(1)) {
            (TokenKind::Ident(_), TokenKind::Comma | TokenKind::RBrace) => {
                let name = self.ident("a field name")?;
                return Ok(FieldInit {
                    span: name.span,
                    value: Expr::new(ExprKind::Name(name.name.clone()), name.span),
                    name,
                    short: true,
                    trivia: Trivia::NONE,
                });
            }
            (TokenKind::Ident(_), TokenKind::Dot | TokenKind::LParen | TokenKind::LBracket) => {
                return self.field_alone()
            }
            _ => {}
        }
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
            short: false,
            trivia: Trivia::NONE,
        })
    }

    /// A field written alone whose value is more than a plain name, `a.name` or `f()`:
    /// reported, and read on as `name: a.name` when it ends in a member's name. Any other
    /// value has no name to fill and is dropped.
    fn field_alone(&mut self) -> PResult<FieldInit> {
        let value = self.expr()?;
        let span = value.span;
        let (name, _) = plain_name(&value);
        let named = name.as_deref().unwrap_or("name");
        self.diags.push(
            Diagnostic::error(span, "a field alone takes a plain name")
                .hint(format!("write {named}: {}", self.shown(&value))),
        );
        let Some(name) = name else {
            return Err(Bail);
        };
        Ok(FieldInit {
            name: Ident { name, span },
            value,
            short: false,
            span,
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
            // A `match` where a value stands gives a value (§7.12); a `(` touching it is
            // a call of the word, `re.match` missing its namespace.
            TokenKind::Ident(word)
                if word == MATCH
                    && self.at_match()
                    && starts_expr(self.nth(1))
                    && !(self.nth(1) == &TokenKind::LParen
                        && self.tokens[self.index(1)].span.start == span.end) =>
            {
                let stmt = self.match_stmt()?;
                let span = stmt.span;
                return Ok(Expr::new(ExprKind::Match(Box::new(stmt)), span));
            }
            TokenKind::Ident(name) => ExprKind::Name(name.clone()),
            TokenKind::Invalid => ExprKind::Error,
            TokenKind::Str(_) | TokenKind::Fenced(_) => {
                return Ok(Expr::new(ExprKind::Str(self.str_lit()), span));
            }
            TokenKind::LBracket => {
                let open = self.bump();
                // A broken literal's error is already reported, and the checker must
                // not judge what is left as a well-formed one.
                let kind = match self.comma_items(open, Noun::List, Self::expr) {
                    (items, true) => ExprKind::List(items),
                    _ => ExprKind::Error,
                };
                return Ok(Expr::new(kind, self.since(open.start)));
            }
            TokenKind::LBrace => {
                let open = self.bump();
                self.map_depth += 1;
                let entries = self.comma_items(open, Noun::Map, Self::map_entry);
                self.map_depth -= 1;
                let kind = match entries {
                    (entries, true) => ExprKind::Map(entries),
                    _ => ExprKind::Error,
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
            TokenKind::Shell(_) | TokenKind::ShellOptions(_) => {
                return Err(self.expected_hint("an expression", DOLLAR_HINT.to_owned()));
            }
            // An `if` or `with` where a value stands gives a value (§7.4, §7.8).
            TokenKind::Kw(Keyword::If) => {
                let stmt = self.if_stmt()?;
                let span = stmt.span;
                return Ok(Expr::new(ExprKind::If(Box::new(stmt)), span));
            }
            TokenKind::Kw(Keyword::With) => {
                let start = span.start;
                let with = self.with()?;
                return Ok(Expr::new(ExprKind::With(Box::new(with)), self.since(start)));
            }
            TokenKind::Kw(Keyword::Jailed) => {
                let start = span.start;
                let jailed = self.jailed()?;
                return Ok(Expr::new(
                    ExprKind::Jailed(Box::new(jailed)),
                    self.since(start),
                ));
            }
            // A `parallel` where a value stands gives its branches' values (§4.11).
            TokenKind::Kw(Keyword::Parallel) => {
                let start = span.start;
                let parallel = self.parallel()?;
                return Ok(Expr::new(
                    ExprKind::Parallel(Box::new(parallel)),
                    self.since(start),
                ));
            }
            // A proc written inline where a value stands (§6.4); one with no block after
            // its header is a proc type, which an argument reads as one.
            TokenKind::Kw(Keyword::Proc) if self.proc_value_here() => {
                return self.inline_proc();
            }
            // `ask critic(p)`: the call to an agent or a session that runs it (§7.3).
            TokenKind::Kw(Keyword::Ask) => return self.ask(),
            _ => return Err(self.expected("an expression")),
        };
        self.bump();
        Ok(Expr::new(kind, span))
    }

    /// Whether the `proc` here opens a proc written as a value, `proc(…) -> T {`, rather than
    /// a proc type: a `{` after the parameter list and the return types, found before a
    /// line break, `;`, `}`, `)` or `]` outside brackets (a line break inside a map or
    /// struct literal is no break). A `,` ends the scan before the header's `->`, and after
    /// it goes on to the next return type, until a `:`, `=` or `:=` shows that what follows
    /// is another parameter or field, or a `{` right after a `,` that opens a map literal.
    /// A bracket left open is read as a proc, whose parse reports it.
    fn proc_value_here(&self) -> bool {
        let mut i = self.index(0) + 1;
        let mut arrow = false;
        while let Some(token) = self.tokens.get(i) {
            match token.kind {
                TokenKind::LBrace => return true,
                TokenKind::Newline if self.map_depth > 0 => i += 1,
                TokenKind::Arrow => {
                    arrow = true;
                    i += 1;
                }
                // A return type never starts with a `{`, so one after the `,` is a map
                // literal, the next argument.
                TokenKind::Comma if arrow => {
                    if self
                        .tokens
                        .get(i + 1)
                        .is_some_and(|t| t.kind == TokenKind::LBrace)
                    {
                        return false;
                    }
                    i += 1;
                }
                TokenKind::Colon | TokenKind::Eq | TokenKind::ColonEq if arrow => return false,
                TokenKind::Newline
                | TokenKind::Semi
                | TokenKind::RBrace
                | TokenKind::Comma
                | TokenKind::RParen
                | TokenKind::RBracket
                | TokenKind::Eof => return false,
                TokenKind::LParen | TokenKind::LBracket => match self.closers[i] {
                    usize::MAX => return true,
                    close => i = close + 1,
                },
                _ => i += 1,
            }
        }
        false
    }

    /// `proc(params) -> T { body }` where a value stands (§6.4), at `proc`. A parameter may
    /// leave its type out, which the checker reads off the proc type the value fits. On the
    /// right of a `:=`, `=` or `return` its return types are the whole list; elsewhere one
    /// type, and a `,` after it is reported once, the rest of the list and the block still
    /// read.
    fn inline_proc(&mut self) -> PResult<Expr> {
        let list = self.list_rets_at.take() == Some(self.peek().span.start);
        let start = self.bump().start;
        let Some(open) = self.eat(&TokenKind::LParen) else {
            return Err(self.expected("`(` and the parameters"));
        };
        let params = self.comma_list(open, Noun::Params, |p| p.param(ParamsOf::Inline));
        let at = if list { RetsAt::Decl } else { RetsAt::Inline };
        let mut rets = self.rets(None, at)?;
        if let (Some(first), true) = (rets.first(), self.at(&TokenKind::Comma)) {
            let rest = self.extra_inline_rets(start, first.span.start)?;
            rets.extend(rest);
        }
        let body = self.block()?;
        let span = self.since(start);
        let proc = Proc {
            type_params: Vec::new(),
            params,
            rets,
            body,
            span,
        };
        Ok(Expr::new(ExprKind::Proc(Box::new(proc)), span))
    }

    /// Reports the return types after the first, at `first`, of the inline proc that
    /// starts at `start`, once, at the list's span, and gives them back as the types they
    /// are, so the proc still returns as many values and the block reads without more
    /// errors.
    fn extra_inline_rets(&mut self, start: usize, first: usize) -> PResult<Vec<Type>> {
        let mut rest = Vec::new();
        while self.eat(&TokenKind::Comma).is_some() {
            rest.push(self.item_part(&TokenKind::LBrace, |p| p.ty(None), error_type)?);
        }
        let list = self.since(first);
        let header = &self.src[start..list.end];
        let hint = format!("make it a local first, name := {header} {{ … }}, and pass name");
        self.diags.push(
            Diagnostic::error(list, "an inline proc here returns at most one type").hint(hint),
        );
        Ok(rest)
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
        let expr = self.with_head(false, Self::expr);
        self.close_bracket(open, start, expr, close, opener, closer)
    }

    /// `expr`, read from `start` inside the `( )` or `[ ]` whose opener (at `open`) is
    /// consumed, and its closer, as [`bracketed`](Self::bracketed) ends one.
    fn close_bracket(
        &mut self,
        open: Span,
        start: usize,
        expr: PResult<Expr>,
        close: &TokenKind,
        opener: &str,
        closer: &str,
    ) -> Expr {
        if let Ok(expr) = expr {
            if self.eat(close).is_none() {
                if matches!(self.peek_kind(), TokenKind::RBrace | TokenKind::Eof) {
                    self.unclosed(open, opener, closer);
                } else {
                    self.expected(&format!("`{closer}`"));
                    self.skip_to_closer(close);
                }
            }
            expr
        } else {
            self.skip_to_closer(close);
            Expr::new(ExprKind::Error, self.since(start))
        }
    }

    /// The items [`comma_items`](Self::comma_items) reads, whole or not.
    fn comma_list<T>(
        &mut self,
        open: Span,
        noun: Noun,
        item: impl FnMut(&mut Self) -> PResult<T>,
    ) -> Vec<T> {
        self.comma_items(open, noun, item).0
    }

    /// The items of a list, map, argument list or parameter list whose opener (at
    /// `open`) is consumed, through its closer, enforcing the §2.6 comma rules, and
    /// whether the list is whole. An item that fails to parse is skipped to its `,` and
    /// the list reads on; the list is whole only when it reaches its closer with every
    /// item read. A list one of whose items ran into a `$` line is not held to the
    /// trailing-comma rule, as that line took its `,`. The items' room is cut to their
    /// count, so a one-entry map nested 100 deep holds no spare room at any level.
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
                    whole = false;
                    break;
                }
                TokenKind::RParen | TokenKind::RBracket => {
                    let token = self.bump_token();
                    self.unmatched(&token);
                    continue;
                }
                _ => {}
            }
            let start = self.peek().span.start;
            if let Ok(value) = self.with_head(false, &mut item) {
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
            } else {
                whole = false;
                self.skip_to_item_end(&close);
                if self.eat(&TokenKind::Comma).is_some() {
                    continue;
                }
                self.eat(&close);
                break;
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
                whole = false;
                break;
            }
        }
        if whole && !shell && !items.is_empty() {
            self.check_trailing_comma(noun, &pieces, trailing);
        }
        items.shrink_to_fit();
        (items, whole)
    }

    /// The §2.6 trailing-comma rule over a closed, non-empty list's pieces.
    fn check_trailing_comma(&mut self, noun: Noun, pieces: &Pieces, trailing: Option<Span>) {
        let whole = noun.whole();
        let a_whole = format!(
            "{} {whole}",
            if whole.starts_with('a') { "an" } else { "a" }
        );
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

    /// `value` or `name=value`, or an argument written with a `~`, which is reported. A value
    /// that fails to parse is skipped and an `Error` stands in, so the argument keeps its place
    /// and the call is not also missing it.
    fn arg(&mut self) -> PResult<Arg> {
        let start = self.peek().span.start;
        if self.eat(&TokenKind::Tilde).is_some() {
            return self.tilde_arg(start);
        }
        let name = match (self.peek_kind(), self.nth(1)) {
            (TokenKind::Ident(_), TokenKind::Eq) => {
                let name = self.ident("an argument name")?;
                self.bump();
                Some(name)
            }
            _ => None,
        };
        let mutable = self.eat_mut();
        let value = self.arg_value()?;
        Ok(Arg {
            name,
            mutable,
            value,
            span: self.since(start),
            trivia: Trivia::NONE,
            pipe: None,
        })
    }

    /// An argument whose `~` (at `start`) is consumed, which §3.7 makes an error: `~` marks a
    /// named-only parameter in a signature, and a call names its argument `name=value`. It is
    /// reported and read on as the hint writes it: `~name=value` as `name=value`, `~name` as
    /// `name=name` and `~a.b` as `b=a.b`; any other value after a lone `~` has no name to bind
    /// and is dropped.
    fn tilde_arg(&mut self, start: usize) -> PResult<Arg> {
        let named = matches!(
            (self.peek_kind(), self.nth(1)),
            (TokenKind::Ident(_), TokenKind::Eq)
        );
        let (name, mutable, value) = if named {
            let name = self.ident("an argument name")?;
            self.bump();
            let mutable = self.eat_mut();
            (Some(name), mutable, self.arg_value()?)
        } else {
            let mutable = self.eat_mut();
            let value = self.expr()?;
            let name = plain_name(&value).0.map(|name| Ident {
                name,
                span: value.span,
            });
            (name, mutable, value)
        };
        let span = self.since(start);
        let written = name.as_ref().map_or("name", |name| name.name.as_str());
        let mut_word = if mutable.is_some() { "mut " } else { "" };
        self.diags.push(
            Diagnostic::error(span, "a named argument takes no ~")
                .hint(format!("write {written}={mut_word}{}", self.shown(&value))),
        );
        let Some(name) = name else {
            return Err(Bail);
        };
        Ok(Arg {
            name: Some(name),
            mutable,
            value,
            span,
            trivia: Trivia::NONE,
            pipe: None,
        })
    }

    /// `expr`'s source as a hint writes it, `…` for one written over lines.
    fn shown(&self, expr: &Expr) -> &str {
        let shown = &self.src[expr.span.start..expr.span.end];
        if shown.contains('\n') {
            "…"
        } else {
            shown
        }
    }

    /// An argument's value: an expression, or a type where its tokens read as a type up
    /// to the argument's end and not as a whole expression (§3.7), `list[Row?]`. Either way the
    /// tokens are read once more at most, so nested calls parse in linear time. A value
    /// that fails to parse is skipped and an `Error` stands in, as
    /// [`item_expr`](Self::item_expr) reads it.
    fn arg_value(&mut self) -> PResult<Expr> {
        let start = self.peek().span.start;
        let before = self.mark();
        let expr = self.expr();
        if expr.is_ok() && self.diags.len() == before.diags && self.at_arg_end() {
            return expr;
        }
        // A proc written inline is never a type, whatever its header or block reports: its
        // `-> A, B {` is not a proc type then a struct literal.
        if matches!(&expr, Ok(proc) if matches!(proc.kind, ExprKind::Proc(_))) {
            return expr;
        }
        // Read the same tokens as a type, and keep the expression's reading to go back to.
        let after = self.mark();
        let expr_diags = self.diags.split_off(before.diags);
        self.rewind(&before);
        if let Ok(ty) = self.ty(None) {
            // A set of strings is a type only to say it is not one.
            if ty.kind != TypeKind::Error && self.at_arg_end() {
                return Ok(Expr::new(ExprKind::Type(Box::new(ty)), self.since(start)));
            }
        }
        self.rewind(&before);
        self.diags.extend(expr_diags);
        self.rewind(&after);
        if let Ok(expr) = expr {
            return Ok(expr);
        }
        self.recover_item(&TokenKind::RParen)?;
        Ok(Expr::new(ExprKind::Error, self.since(start)))
    }

    /// The reply type in the brackets after the member that makes an agent, `[` at `open`
    /// consumed, and the `]`: `claude.agent[Report?](…)` (§9.3), as an [`ExprKind::Type`].
    /// What reads as no type is read as an index's expression, which the declaration
    /// reports.
    fn reply_index(&mut self, open: Span) -> Expr {
        let start = self.peek().span.start;
        let before = self.mark();
        if let Ok(ty) = self.ty(None) {
            if ty.kind != TypeKind::Error && self.at(&TokenKind::RBracket) {
                let expr = Expr::new(ExprKind::Type(Box::new(ty)), self.since(start));
                self.bump();
                return expr;
            }
        }
        self.rewind(&before);
        self.bracketed(open, &TokenKind::RBracket, "[", "]")
    }

    /// Whether the `[` just consumed closes on a `]` that a `(` directly follows, so the
    /// bracket stands between a name and its call's arguments: `json.decode[T](text)`.
    fn call_follows(&self) -> bool {
        let close = self.closers[self.pos - 1];
        close != usize::MAX
            && self.tokens[close].kind == TokenKind::RBracket
            && self
                .tokens
                .get(close + 1)
                .is_some_and(|next| next.kind == TokenKind::LParen)
    }

    /// The bracket between a name and its call's arguments, `[` at `open` consumed, and
    /// the `]`: `json.decode[list[Row?]](text)` (§14.10). Its tokens are read as an
    /// expression, so `steps[i](x)` indexes by `i`, or as a type where they read as one up
    /// to the `]` and not as a whole expression, as [`arg_value`](Self::arg_value) reads an
    /// argument; the resolver says which the call takes.
    fn call_index(&mut self, open: Span) -> Expr {
        let start = self.peek().span.start;
        let before = self.mark();
        let expr = self.expr();
        if expr.is_ok() && self.diags.len() == before.diags && self.at(&TokenKind::RBracket) {
            return self.close_bracket(open, start, expr, &TokenKind::RBracket, "[", "]");
        }
        // Read the same tokens as a type, and keep the expression's reading to go back to.
        let after = self.mark();
        let expr_diags = self.diags.split_off(before.diags);
        self.rewind(&before);
        if let Ok(ty) = self.ty(None) {
            if ty.kind != TypeKind::Error && self.at(&TokenKind::RBracket) {
                let ty = Expr::new(ExprKind::Type(Box::new(ty)), self.since(start));
                self.bump();
                return ty;
            }
            // Several types, `pair[int, str](…)`: a generic proc's (§8.7).
            if ty.kind != TypeKind::Error && self.at(&TokenKind::Comma) {
                if let Some(types) = self.more_types(ty) {
                    return Expr::new(ExprKind::Types(types), self.since(start));
                }
            }
        }
        self.rewind(&before);
        self.diags.extend(expr_diags);
        self.rewind(&after);
        self.close_bracket(open, start, expr, &TokenKind::RBracket, "[", "]")
    }

    /// `first` and the types after it, at the `,` that follows `first` in a call's
    /// brackets, through the `]`; `None`, with the parse anywhere, where one does not read
    /// as a type.
    fn more_types(&mut self, first: Type) -> Option<Vec<Type>> {
        let mut types = vec![first];
        while self.eat(&TokenKind::Comma).is_some() {
            match self.ty(None) {
                Ok(ty) if ty.kind != TypeKind::Error => types.push(ty),
                _ => return None,
            }
        }
        self.eat(&TokenKind::RBracket)?;
        Some(types)
    }

    /// Whether the next token ends a call's argument: its `,`, the `)` that closes the
    /// call, or a line break.
    fn at_arg_end(&self) -> bool {
        matches!(
            self.peek_kind(),
            TokenKind::Comma | TokenKind::RParen | TokenKind::Newline
        )
    }

    /// Where the parse is, for a speculative read to go back to.
    fn mark(&self) -> Mark {
        Mark {
            pos: self.pos,
            last_end: self.last_end,
            diags: self.diags.len(),
            retired: self.retired,
            depth: self.depth,
            too_deep: self.too_deep,
            map_depth: self.map_depth,
        }
    }

    /// Goes back to `mark`, dropping every diagnostic reported since.
    fn rewind(&mut self, mark: &Mark) {
        self.pos = mark.pos;
        self.last_end = mark.last_end;
        self.diags.truncate(mark.diags);
        self.retired = mark.retired;
        self.depth = mark.depth;
        self.too_deep = mark.too_deep;
        self.map_depth = mark.map_depth;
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
        let mut inner = Parser::new(self.src, tokens, self.broken, self.depth, true, self.agents);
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

/// An operator between two operands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Infix {
    /// One that folds into an [`ExprKind::Binary`].
    Binary(BinaryOp),
    /// `|>`, which folds into the call on its right (§6.8).
    Pipe,
}

/// An infix operator and its level, loosest first (§6.1): `||` 1, `&&` 2,
/// comparisons 3, `??` 4, `|>` 5, `+ -` 6, `* /` 7.
fn infix_op(kind: &TokenKind) -> Option<(Infix, u8)> {
    let binary = |op, level| (Infix::Binary(op), level);
    Some(match kind {
        TokenKind::OrOr => binary(BinaryOp::Or, 1),
        TokenKind::AndAnd => binary(BinaryOp::And, 2),
        TokenKind::EqEq => binary(BinaryOp::Eq, COMPARISON),
        TokenKind::BangEq => binary(BinaryOp::Ne, COMPARISON),
        TokenKind::Lt => binary(BinaryOp::Lt, COMPARISON),
        TokenKind::Le => binary(BinaryOp::Le, COMPARISON),
        TokenKind::Gt => binary(BinaryOp::Gt, COMPARISON),
        TokenKind::Ge => binary(BinaryOp::Ge, COMPARISON),
        TokenKind::Kw(Keyword::In) => binary(BinaryOp::In, COMPARISON),
        TokenKind::QuestionQuestion => binary(BinaryOp::Coalesce, 4),
        TokenKind::PipeGt => (Infix::Pipe, 5),
        TokenKind::Plus => binary(BinaryOp::Add, 6),
        TokenKind::Minus => binary(BinaryOp::Sub, 6),
        TokenKind::Star => binary(BinaryOp::Mul, 7),
        TokenKind::Slash => binary(BinaryOp::Div, 7),
        _ => return None,
    })
}

/// Whether `expr` is a name path, a name or `self` and then any `.name` members (`a`,
/// `str.trim`, `self.x`): a right side of `|>` that is called with its left (§6.8).
pub(crate) fn name_path(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Name(_) | ExprKind::SelfRef => true,
        ExprKind::Field {
            base,
            member: Member::Name(_),
        } => name_path(base),
        _ => false,
    }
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
/// the parameter, field or proc that `owner` names: `Target :: enum { Staging,
/// Production }`. Each plain string becomes an `Ada_Case` member; one that
/// interpolates or spells no name is left out.
fn enum_for(owner: Option<&str>, strings: &[StrLit]) -> String {
    let name = owner
        .and_then(|owner| Case::Ada.fix(owner))
        .unwrap_or_else(|| "Name".to_owned());
    let mut members: Vec<String> = Vec::new();
    for text in strings.iter().filter_map(StrLit::plain) {
        let word: String = text
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        if let Some(member) = Case::Ada.fix(&word) {
            if !members.contains(&member) {
                members.push(member);
            }
        }
    }
    let members = if members.is_empty() {
        "…".to_owned()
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
            | TokenKind::Kw(
                Keyword::True
                    | Keyword::False
                    | Keyword::Nil
                    | Keyword::SelfKw
                    | Keyword::If
                    | Keyword::With
                    | Keyword::Jailed
                    | Keyword::Parallel
                    | Keyword::Proc
                    | Keyword::Ask
            )
            | TokenKind::LBracket
            | TokenKind::LBrace
            | TokenKind::LParen
            | TokenKind::Minus
            | TokenKind::Bang
            | TokenKind::Dot
    )
}

/// Whether `kind`, right after a key, starts that key's value rather than
/// continuing a statement: what makes `key { IDENT … }` a nested body. `ask` is left out:
/// a setting's value is read at load, where no agent can be asked, so `key { name ask … }`
/// stays a code block.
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
/// call, field, further index or assignment, or the `<-` written for a call, which is
/// reported there.
fn continues_statement(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::LParen
            | TokenKind::Dot
            | TokenKind::LBracket
            | TokenKind::LArrow
            | TokenKind::Eq
            | TokenKind::OpEq(_)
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

/// Whether `expr` is a qualified name whose segment before the last is type-like too,
/// `time.Weekday.Mon` or `Weekday.Mon`: a member of an enum, whose type's name is the
/// segment before it, never a struct's type, so a `{` after it opens a block (§5.2).
fn enum_member_name(expr: &Expr) -> bool {
    let ExprKind::Field { base, .. } = &expr.kind else {
        return false;
    };
    match &base.kind {
        ExprKind::Name(name) => type_like(name),
        ExprKind::Field {
            member: Member::Name(member),
            ..
        } => type_like(&member.name),
        _ => false,
    }
}

/// Whether `ty`, read after an `Ada_Case` name's `::`, is spelled as a type: anything but a
/// name whose last segment reads as a value's or a constant's, or that is an enum's member,
/// `Verdict.Approved`, its last segment's before it type-like too (see `enum_member_name`),
/// a `?` after it making it a type whatever its name.
fn spelled_as_type(ty: &Type) -> bool {
    let name = match &ty.kind {
        TypeKind::Named(name) => {
            if let [.., owner, _] = name.segments.as_slice() {
                if type_like(&owner.name) {
                    return false;
                }
            }
            name
        }
        TypeKind::Applied { name, .. } => &**name,
        _ => return true,
    };
    name.segments
        .last()
        .is_some_and(|last| type_like(&last.name))
}

/// Whether `name` reads as a type's (§1.5): an ASCII capital first and an ASCII lower-case
/// letter in it, `Repo`, `Http_Request` or `HTTPRequest`, and never a constant's `MAX` or `N`
/// or a value's `name`. A lone capital such as `T` is a type's case too, though it does not
/// read so: see `naming::is_type_cased`.
pub(crate) fn type_like(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
        && name.bytes().any(|b| b.is_ascii_lowercase())
}

/// The name `value` fills when written alone, a struct field or a `~name` argument, and
/// whether it is that name itself: `name` gives `name` and is plain; `a.name` gives `name`
/// and is not; any other value gives none.
fn plain_name(value: &Expr) -> (Option<String>, bool) {
    match &value.kind {
        ExprKind::Name(name) => (Some(name.clone()), true),
        ExprKind::Field {
            member: Member::Name(member),
            ..
        } => (Some(member.name.clone()), false),
        _ => (None, false),
    }
}

/// Whether `expr` is the member that makes an agent, `claude.agent` or `kanban.fast_agent`
/// (§9.1), whose brackets hold a reply type.
fn agent_member(expr: &Expr) -> bool {
    let ExprKind::Field {
        base,
        member: Member::Name(member),
    } = &expr.kind
    else {
        return false;
    };
    matches!(base.kind, ExprKind::Name(_)) && ast::makes_agent(&member.name)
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
/// it (§5.1): its `afkd.` spelling, or for an agent, the kinds of `agents` and a plugin's.
fn lowercase_builtin(word: &str, agents: &[AgentDecl]) -> Option<String> {
    let afkd = match word {
        "agent" => {
            let kinds: Vec<String> = agents
                .iter()
                .map(|d| format!("`{}.Agent`", d.kind))
                .collect();
            let kinds = if kinds.is_empty() {
                String::new()
            } else {
                format!("{} or ", kinds.join(", "))
            };
            return Some(format!(
                "an agent's type names its kind: write {kinds}a plugin's `<leaf>.Agent`"
            ));
        }
        "jail" => "afkd.Jail",
        "queue" => "afkd.Queue",
        "service" => "afkd.Service",
        "scope" => "afkd.Scope",
        _ => return None,
    };
    Some(format!("built-in types live in afkd: write `{afkd}`"))
}
