//! The v2 syntax tree (reference §2-§6, §12): purely syntactic, every node
//! keeping the byte [`Span`] it was parsed from. Where the parser met an error the node is
//! still built, with [`ExprKind::Error`] standing in, and the comments and blank lines
//! between nodes ride as [`Trivia`] for the printer.

use std::fmt;
use std::mem;

use serde::{Deserialize, Serialize};

use crate::diag::Span;
use crate::dollar::Quote;
use crate::float::Float;
use crate::lexer::DurationUnit;

/// An identifier and where it was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ident {
    /// The spelling.
    pub name: String,
    /// The identifier's span.
    pub span: Span,
}

/// A dotted name in a kind or type position: `claude`, `kanban.pr`, `afkd.Run`,
/// `shared.Repo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QName {
    /// The segments, at least one.
    pub segments: Vec<Ident>,
    /// From the first segment to the last.
    pub span: Span,
}

/// One parsed config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// The `import` lines, in source order, a misplaced late one included.
    pub imports: Vec<Import>,
    /// Declarations and `daemon` blocks, in source order.
    pub items: Vec<Item>,
    /// The whole file.
    pub span: Span,
    /// The comments and blank lines before the end of the file.
    pub end: Trivia,
    /// The text of the `///` lines at the very top of the file (reference §1.2), before its
    /// first import or declaration and with a blank line after them; it takes no tags.
    pub description: Option<String>,
}

/// `import "name"`, `import "std:fs" [as alias]` or `import "@scope/name" [as alias]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    /// The path as written, without quotes.
    pub path: String,
    /// The path string's span, quotes included.
    pub path_span: Span,
    /// A package, a std package or a plugin, by the path.
    pub kind: ImportKind,
    /// The `as` name.
    pub alias: Option<Ident>,
    /// From `import` to the path or alias.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
}

/// What an `import` names (reference §12.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportKind {
    /// A package of the config tree: `import "shared"`.
    Package,
    /// An installed plugin: `import "@scope/name"`.
    Plugin,
    /// A std package: `import "afkd"`, `import "std:fs"`, `import "ai:claude"`.
    Std,
}

/// One top-level item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// `name :: value`.
    Decl(Decl),
    /// The `daemon { … }` block (reference §15.1).
    Daemon(Daemon),
    /// A test block, `test "name" { … }` (reference §19).
    Test(Test),
}

impl Item {
    /// The item's span.
    #[must_use]
    pub fn span(&self) -> Span {
        match self {
            Self::Decl(decl) => decl.span,
            Self::Daemon(daemon) => daemon.span,
            Self::Test(test) => test.span,
        }
    }
}

/// `test "name" { … }`: a test of its package, which `afk test` runs (reference §19).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Test {
    /// The test's name, a plain string.
    pub name: String,
    /// The name's string literal, quotes included.
    pub name_span: Span,
    /// The body, run as a proc's with no parameters.
    pub body: Block,
    /// From `test` to the closing `}`.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
}

/// `daemon { … }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Daemon {
    /// The settings.
    pub body: Body,
    /// From `daemon` to the closing `}`.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
}

/// `name :: value`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decl {
    /// The declared name.
    pub name: Ident,
    /// The right side.
    pub value: DeclValue,
    /// From the name to the end of the value.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
    /// The text of the `///` lines directly above it (reference §1.2), whatever it declares;
    /// for a proc, the lines before its first tag.
    pub description: Option<String>,
}

/// What a declaration declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeclValue {
    /// A constant: any expression.
    Const(Expr),
    /// A `queue`, `jail`, `agent(kind)`, `service(kind)`, or in a block an agent made by
    /// a call, `claude.agent(…)`.
    Def(Definition),
    /// A `proc`.
    Proc(Proc),
    /// A struct type: `struct { field: type, … }` (reference §2.5).
    Struct(StructDecl),
    /// An enum type: `enum { member, … }` (reference §2.4).
    Enum(EnumDecl),
    /// A struct constant written as a settings body: `Target { key value … }` (reference
    /// §5.3).
    StructBody(StructBody),
    /// A type alias: `Paths :: list[str]`, a second name for the type written (reference
    /// §2.14).
    Alias(AliasDecl),
}

impl Decl {
    /// The type parameters in brackets after the name, `first[T] :: proc(…)` (reference
    /// §6.7), `Box[T] :: struct { … }` (§2.5) or `Slot[T] :: Box[T]` (§2.14): a proc's, a
    /// struct's or a type alias's, and none for any other declaration.
    #[must_use]
    pub fn type_params(&self) -> &[Ident] {
        match &self.value {
            DeclValue::Proc(proc) => &proc.type_params,
            DeclValue::Struct(decl) => &decl.type_params,
            DeclValue::Alias(alias) => &alias.type_params,
            _ => &[],
        }
    }
}

impl DeclValue {
    /// The value's span.
    #[must_use]
    pub fn span(&self) -> Span {
        match self {
            Self::Const(expr) => expr.span,
            Self::Def(def) => def.span,
            Self::Proc(proc) => proc.span,
            Self::Struct(decl) => decl.span,
            Self::Enum(decl) => decl.span,
            Self::StructBody(decl) => decl.span,
            Self::Alias(decl) => decl.ty.span,
        }
    }
}

/// `Name :: type` (reference §2.14): a second name for exactly the type written, or
/// `Name[T] :: type`, the type written with the types it is given in place of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasDecl {
    /// The type parameters in brackets after its name, `Slot[T] :: Box[T]` (reference §2.14);
    /// none for an alias that takes none.
    pub type_params: Vec<Ident>,
    /// The type it names.
    pub ty: Type,
}

/// A definition: its kind, the kind argument in parentheses, and its settings. An agent is
/// declared as a block, `agent(claude) { … }`, in every block (reference §7.1). The
/// call `claude.agent(…)` is kept only so the load can refuse `name :: claude.agent(…)`:
/// an agent declared with `::` is a block. A block written as a local's value,
/// `x := agent(claude) { … }`, is read as a block, so it is refused once. An agent takes no
/// reply type: one written after `->` or in the call's brackets is kept only to be refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    /// `queue`, `jail`, `agent` or `service`.
    pub kind: DefKind,
    /// The kind word's span; an agent's call's member, `agent` in `claude.agent`.
    pub kind_span: Span,
    /// `interval` in `service(interval)`; an agent's kind, `claude` in `agent(claude)` and
    /// `claude.agent(…)`, `kanban.fast` in `agent(kanban.fast)` and `kanban.fast_agent(…)`,
    /// spanning a call's callee.
    pub arg: Option<QName>,
    /// The `-> T` of an agent's block or the `[T]` of its call, as written: an agent takes no
    /// reply type, so the checker refuses it (reference §7.1).
    pub ret: Option<Type>,
    /// The settings; a bare `queue`, a bare `agent(kind)` and an agent's call have none.
    pub body: Option<Body>,
    /// The call that makes an agent, as written: `claude.agent(model="opus")`. Boxed, so
    /// no definition grows.
    pub call: Option<Box<Expr>>,
    /// Whether it is an agent's block written as a local's value, `x := agent(claude) { … }`,
    /// which the checker refuses: a local agent is made by a call.
    pub colon_eq: bool,
    /// From the kind word to the body's `}`, or to the `)` or kind word without one; an
    /// agent's call.
    pub span: Span,
}

impl Definition {
    /// The arguments of the call that makes an agent: its settings (reference §7.2); none for
    /// any other definition.
    #[must_use]
    pub fn args(&self) -> &[Arg] {
        self.call
            .as_deref()
            .and_then(agent_callee)
            .map_or(&[], |callee| callee.args)
    }
}

/// The four definition kinds (reference §5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DefKind {
    /// `queue`
    Queue,
    /// `jail`
    Sandbox,
    /// `agent(kind)`, or in a block also an agent made by `claude.agent(…)` (reference §7.1).
    Agent,
    /// `service(kind)`
    Service,
}

/// The member of an agent package or plugin that makes an agent of its main kind:
/// `claude.agent(…)`, `kanban.agent(…)` (reference §7.1).
pub const AGENT_CALL: &str = "agent";

/// What a member makes an agent of another worker kind ends with: `kanban.fast_agent(…)`.
pub const AGENT_CALL_SUFFIX: &str = "_agent";

/// Where a kind is named: in the call that makes an agent, `kanban.fast_agent(…)`, or in the
/// parentheses of a definition, `agent(kanban.fast)` and `service(kanban.pr)` (§5.1, §7.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KindForm {
    /// The call that makes an agent.
    Call,
    /// A definition's parentheses, as a service's kind always is.
    Definition,
}

impl KindForm {
    /// The form definition `def`'s kind is named in.
    pub(crate) fn of(def: &Definition) -> Self {
        match def.call {
            Some(_) => Self::Call,
            None => Self::Definition,
        }
    }
}

/// How kind `kind` of plugin or package `first` is named in role `role` and form `form`,
/// its main kind with no `kind`: an agent's call by its callee, `kanban.fast_agent` and
/// `kanban.agent` (§7.1), and a definition by its kind, `kanban.fast` and `kanban`.
pub(crate) fn kind_spelled(
    role: DefKind,
    form: KindForm,
    first: &str,
    kind: Option<&str>,
) -> String {
    match (role, form, kind) {
        (DefKind::Agent, KindForm::Call, None) => format!("{first}.{AGENT_CALL}"),
        (DefKind::Agent, KindForm::Call, Some(kind)) => {
            format!("{first}.{kind}{AGENT_CALL_SUFFIX}")
        }
        (_, _, None) => first.to_owned(),
        (_, _, Some(kind)) => format!("{first}.{kind}"),
    }
}

/// What makes kind `kind` of `first` in role `role` and form `form`, as a hint writes it:
/// the call that makes an agent, `kanban.fast_agent(…)`, or a definition's head,
/// `agent(kanban.fast)` and `service(kanban.pr)`.
pub(crate) fn kind_written(
    role: DefKind,
    form: KindForm,
    first: &str,
    kind: Option<&str>,
) -> String {
    let spelled = kind_spelled(role, form, first, kind);
    match (role, form) {
        (DefKind::Agent, KindForm::Call) => format!("{spelled}(…)"),
        _ => format!("{}({spelled})", role.as_str()),
    }
}

/// The parts of a call that makes an agent, as written: `claude.agent(…)`,
/// `kanban.fast_agent(…)` (reference §7.1).
#[derive(Debug, Clone, Copy)]
pub struct AgentCallee<'a> {
    /// The package or plugin before the `.`: `claude`, `kanban`.
    pub leaf: &'a str,
    /// The leaf's span.
    pub leaf_span: Span,
    /// The worker kind the member names before [`AGENT_CALL_SUFFIX`], and its span: `fast`
    /// in `kanban.fast_agent`; none for `.agent`.
    pub kind: Option<(&'a str, Span)>,
    /// The member's span: `agent`, `fast_agent`.
    pub member: Span,
    /// From the leaf to the member's end: `claude.agent`.
    pub callee: Span,
    /// The brackets after the member, as written, which an agent takes none of (§9.3): kept
    /// only so the checker can refuse them; none without them.
    pub reply: Option<&'a Expr>,
    /// The call's arguments.
    pub args: &'a [Arg],
}

impl AgentCallee<'_> {
    /// The kind the call names, as a definition's kind argument reads it: `claude` for
    /// `claude.agent`, `kanban.fast` for `kanban.fast_agent`, spanning the callee.
    #[must_use]
    pub fn kind_name(&self) -> QName {
        let leaf = Ident {
            name: self.leaf.to_owned(),
            span: self.leaf_span,
        };
        let mut segments = vec![leaf];
        segments.extend(self.kind.map(|(name, span)| Ident {
            name: name.to_owned(),
            span,
        }));
        QName {
            segments,
            span: self.callee,
        }
    }
}

/// Whether a member named `member` makes an agent, by its name: `agent`, or a worker
/// kind's word before [`AGENT_CALL_SUFFIX`], `fast_agent` (reference §7.1).
#[must_use]
pub fn makes_agent(member: &str) -> bool {
    member == AGENT_CALL
        || member
            .strip_suffix(AGENT_CALL_SUFFIX)
            .is_some_and(|kind| !kind.is_empty() && !kind.ends_with('_'))
}

/// The parts of `expr` when it is a call that makes an agent by its shape: `<leaf>.agent(…)`
/// or `<leaf>.<kind>_agent(…)`, with or without the brackets it is refused for. Whether the leaf
/// is an agent package or a plugin is the resolver's to judge.
#[must_use]
pub fn agent_callee(expr: &Expr) -> Option<AgentCallee<'_>> {
    let ExprKind::Call { callee, args } = &expr.kind else {
        return None;
    };
    let (field, reply) = match &callee.kind {
        ExprKind::Index { base, index } => (&**base, Some(&**index)),
        _ => (&**callee, None),
    };
    let ExprKind::Field {
        base,
        member: Member::Name(member),
    } = &field.kind
    else {
        return None;
    };
    let ExprKind::Name(leaf) = &base.kind else {
        return None;
    };
    if !makes_agent(&member.name) {
        return None;
    }
    let kind = member.name.strip_suffix(AGENT_CALL_SUFFIX).map(|word| {
        (
            word,
            Span::new(member.span.start, member.span.start + word.len()),
        )
    });
    Some(AgentCallee {
        leaf,
        leaf_span: base.span,
        kind,
        member: member.span,
        callee: Span::new(base.span.start, member.span.end),
        reply,
        args,
    })
}

impl DefKind {
    /// The kind's spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Sandbox => "jail",
            Self::Agent => "agent",
            Self::Service => "service",
        }
    }
}

/// `struct { field: type, … }` (reference §2.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructDecl {
    /// The type parameters in brackets after its name, `Box[T] :: struct { … }`; none for
    /// a struct that takes none.
    pub type_params: Vec<Ident>,
    /// The fields, in order; the parser reports an empty list.
    pub fields: Vec<FieldDecl>,
    /// From `struct` to the closing `}`.
    pub span: Span,
    /// The comments and blank lines before its closing `}`.
    pub end: Trivia,
}

/// One field of a struct: `name: type`, `name: type = default` or `name := default`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDecl {
    /// The field's name.
    pub name: Ident,
    /// Its type; `None` only for `name := default`, whose type is its default's
    /// (reference §2.5). A type that does not read is an `Error` type, not `None`.
    pub ty: Option<Type>,
    /// Its default, a load-time value a literal that leaves the field out holds.
    pub default: Option<Expr>,
    /// From the name to the end of the type or default.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
    /// The text of the `///` lines directly above it (reference §1.2).
    pub description: Option<String>,
}

impl FieldDecl {
    /// Whether a literal may leave the field out: it has a default, or its written type
    /// is `T?`, and then holds `nil`.
    #[must_use]
    pub fn may_be_left_out(&self) -> bool {
        self.default.is_some()
            || self
                .ty
                .as_ref()
                .is_some_and(|ty| matches!(ty.kind, TypeKind::Optional(_)))
    }
}

/// `enum { member, … }` (reference §2.4): each member a name alone, or a name with the
/// types of the values it carries, `failed(str, int)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumDecl {
    /// The members, in order; the parser reports an empty list.
    pub members: Vec<EnumMember>,
    /// From `enum` to the closing `}`.
    pub span: Span,
    /// The comments and blank lines before its closing `}`.
    pub end: Trivia,
}

/// One member of an enum: `queued`, or `failed(str, int)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumMember {
    /// The member's name.
    pub name: Ident,
    /// The values it carries, in order; empty for a member that carries none.
    pub values: Vec<MemberValue>,
    /// From the name to the closing `)`, or the name alone.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
    /// The text of the `///` lines directly above it (reference §1.2).
    pub description: Option<String>,
}

impl EnumMember {
    /// The member as a hint writes it built: `queued`, or `failed(…, …)`, one `…` per value
    /// it carries.
    #[must_use]
    pub fn built(&self) -> String {
        built_member(&self.name.name, self.values.len())
    }
}

/// One value an enum member carries: `str` of `failed(str, int)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberValue {
    /// The value's type.
    pub ty: Type,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
}

/// Member `name` built with `values` values, as a hint writes it: `queued`, or
/// `failed(…, …)`, one `…` per value.
#[must_use]
pub fn built_member(name: &str, values: usize) -> String {
    if values == 0 {
        return name.to_owned();
    }
    format!("{name}({})", vec!["…"; values].join(", "))
}

/// `Target { key value … }`, a struct constant written as a settings body (reference §5.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructBody {
    /// The header, the name the body fills in: `Target`, `deploy.Target`. The resolver
    /// judges that it names a struct.
    pub header: QName,
    /// The settings.
    pub body: Body,
    /// From the header's name to the body's `}`.
    pub span: Span,
}

/// `proc(params) -> T { body }` (reference §6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    /// The type parameters written in brackets after the name it is declared under,
    /// `first[T] :: proc(…)` (reference §6.7); empty for a proc that takes none.
    pub type_params: Vec<Ident>,
    /// The parameters, in order.
    pub params: Vec<Param>,
    /// The `-> T` or the bare list `-> A, B` of return types; empty returns nothing.
    pub rets: Vec<Type>,
    /// The statements.
    pub body: Block,
    /// From `proc` to the body's `}`.
    pub span: Span,
}

/// A proc parameter: `name: T`, `name := default` or `name: T = default`, with an
/// optional leading `~` (reference §6.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    /// The `mut` that makes the parameter the caller's variable: the proc's changes to
    /// it reach what the caller passes with `mut` (reference §6.2).
    pub mutable: Option<Span>,
    /// The `~` that makes it named-only.
    pub named_only: Option<Span>,
    /// The parameter's name.
    pub name: Ident,
    /// Its type, if written.
    pub ty: Option<Type>,
    /// Its default, if written.
    pub default: Option<Expr>,
    /// From the `mut`, `~` or name to the end of the type or default.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
}

/// A written type (reference §2.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Type {
    /// Which type.
    pub kind: TypeKind,
    /// The type's span.
    pub span: Span,
}

/// The types a signature can name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeKind {
    /// `int`
    Int,
    /// `float`
    Float,
    /// `bool`
    Bool,
    /// `str`
    String,
    /// `duration`
    Duration,
    /// `list[T]`
    List(Box<Type>),
    /// `map[K, V]`: its key type, then its value type.
    Map(Box<Type>, Box<Type>),
    /// `result[T, E]`: a `T` that worked or an `E` that did not (reference §2.13).
    Result(Box<Type>, Box<Type>),
    /// `T?`, a `T` or `nil` (reference §2.6).
    Optional(Box<Type>),
    /// A named type: a std type such as `afkd.Run` or `claude.Agent`, a plugin's
    /// handle type such as `kanban.Card`, or a user struct, enum or type alias,
    /// bare (`Repo`) or of another package (`shared.Repo`). The resolver judges the name.
    Named(QName),
    /// A named type with types in brackets: a struct or an alias that takes type parameters
    /// with its types, `Pair[int, str]` (§2.5), or, written and refused, an agent or session
    /// type with a reply type, `claude.Agent[list[Bad_File]]` (reference §7.3). The checker
    /// judges which the name is and how many types it takes.
    Applied {
        /// The named type; boxed, so no type grows.
        name: Box<QName>,
        /// The types in the brackets, in order: at least one.
        args: Vec<Type>,
    },
    /// `proc(params) -> T`: a proc value's type (reference §2.7), also the type of a
    /// struct's proc field (reference §2.5). Boxed, so no type grows.
    Proc(Box<ProcType>),
    /// `!`: the return type of a proc that never returns (reference §6.1), written only alone
    /// after the `->` of a proc or a proc type.
    Never,
    /// `nil`: the value type of a result that gives nothing, as in `result[nil, fs.Error]`
    /// (reference §2.13), and written nowhere else.
    Nil,
    /// `_`: stands only for a result's value in a parameter's type, as in
    /// `res: result[_, fs.Error]` (reference §2.13), and is written nowhere else.
    Discard,
    /// Stands in for a type that could not be read; the error is already reported.
    Error,
}

/// `proc(name: T, ~name: T = _, …) -> R`: a proc value's type (reference §2.7), also the
/// type of a struct's proc field (reference §2.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcType {
    /// The parameters, in order; each is named and typed.
    pub params: Vec<TypeParam>,
    /// The `-> T` return type, or the bare list `-> A, B` of a proc type alias's or a
    /// plugin-declared slot's; a proc type written inside another type returns one. Empty
    /// returns nothing.
    pub rets: Vec<Type>,
}

/// A proc type's parameter: `name: T`, with an optional leading `~` and a trailing `= _`
/// that says a call may leave it out (reference §2.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeParam {
    /// The `mut` that makes it the caller's variable.
    pub mutable: Option<Span>,
    /// The `~` that makes it named-only.
    pub named_only: Option<Span>,
    /// The parameter's name; only a named-only one's counts.
    pub name: Ident,
    /// Its type; a proc type must write one.
    pub ty: Option<Type>,
    /// What follows its `=`: the `_` that marks a default, or the value written in its
    /// place, which the parser reports and reads as `_`.
    pub default: Option<Span>,
    /// From the `mut`, `~` or name to the end of the type or `_`.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
}

/// `for binds in iter`: the head of a `for` statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForHead {
    /// One or two names; `_` included as written.
    pub binds: Vec<Ident>,
    /// What is iterated.
    pub iter: ForIter,
    /// From `for` to the end of the iterated expression.
    pub span: Span,
}

/// What a `for` iterates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForIter {
    /// A list or map.
    Expr(Expr),
    /// `lo..<hi`.
    Range {
        /// The first value.
        lo: Expr,
        /// One past the last value.
        hi: Expr,
    },
}

impl ForIter {
    fn exprs(&self) -> Vec<&Expr> {
        match self {
            Self::Expr(value) => vec![value],
            Self::Range { lo, hi } => vec![lo, hi],
        }
    }

    fn exprs_mut(&mut self) -> Vec<&mut Expr> {
        match self {
            Self::Expr(value) => vec![value],
            Self::Range { lo, hi } => vec![lo, hi],
        }
    }

    /// From the expression's, or the range's `lo`, start to its end.
    #[must_use]
    pub fn span(&self) -> Span {
        match self {
            Self::Expr(expr) => expr.span,
            Self::Range { lo, hi } => Span::new(lo.span.start, hi.span.end),
        }
    }
}

/// A settings body, `{ key value … }` (reference §5.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Body {
    /// The settings, in source order.
    pub settings: Vec<Setting>,
    /// From `{` to `}`.
    pub span: Span,
    /// The comments and blank lines before its closing `}`.
    pub end: Trivia,
}

/// `key value`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting {
    /// The key.
    pub key: Ident,
    /// Its value.
    pub value: SettingValue,
    /// From the key to the end of the value.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
}

/// A setting's value, read without the schema: the checker decides whether the key
/// takes what was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingValue {
    /// An expression: a literal, a name, a bare enum word, a list, a map literal. A bare
    /// comma list, `a, b`, is the [`ExprKind::List`] `[ a, b ]` is, spanning its items.
    Expr(Expr),
    /// `lo~hi`, a jittered duration.
    Jitter {
        /// The low end.
        lo: Expr,
        /// The high end.
        hi: Expr,
        /// From `lo` to `hi`.
        span: Span,
    },
    /// Statements in braces with no parameter list. Empty braces `{ }` read as an empty
    /// block too, so the checker takes an empty `Block` for an empty map or body where
    /// its type wants one; a code slot written this way lacks its proc.
    Block(Block),
    /// A code slot: `on_run proc(run, card) { … }` (reference §10.3).
    Slot(Slot),
    /// A nested settings body: `panels { board { limit 50 } }`.
    Body(Body),
}

impl SettingValue {
    /// The value's span.
    #[must_use]
    pub fn span(&self) -> Span {
        match self {
            Self::Expr(expr) => expr.span,
            Self::Jitter { span, .. } => *span,
            Self::Block(block) => block.span,
            Self::Slot(slot) => slot.span,
            Self::Body(body) => body.span,
        }
    }
}

/// `proc(params) { statements }` after a code slot's key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    /// The parameters, in order.
    pub params: Vec<SlotParam>,
    /// From `(` to `)`.
    pub params_span: Span,
    /// The statements.
    pub body: Block,
    /// From `proc` to the body's `}`; from `(` in a slot written without its `proc`.
    pub span: Span,
}

/// A slot parameter: `name`, whose type is the one its kind or schema passes there, or
/// `name: T`, whose type must be that one (reference §10.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotParam {
    /// The parameter's name; `_` skips it.
    pub name: Ident,
    /// Its type as written; `None` when it is left out, and then the kind's.
    pub ty: Option<Type>,
    /// From the name to the end of the type.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
}

/// `{ statements }` (reference §4.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// The statements, in order.
    pub stmts: Vec<Stmt>,
    /// From `{` to `}`, or to its last token when it is [`Block::closed`] by none.
    pub span: Span,
    /// Whether a `}` closes it. The parser reports one that runs to the end of the file
    /// unclosed, and the checker says nothing of its end.
    pub closed: bool,
    /// The comments and blank lines before its closing `}`.
    pub end: Trivia,
}

impl Block {
    /// Hands `visit` each statement of the block and every one nested in them, in source
    /// order, as [`Stmt::each`] does.
    pub(crate) fn each<'a>(&'a self, visit: &mut impl FnMut(&'a Stmt)) {
        for stmt in &self.stmts {
            stmt.each(visit);
        }
    }
}

/// One statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stmt {
    /// Which statement.
    pub kind: StmtKind,
    /// The statement's span, without its terminator.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
}

impl Stmt {
    /// A statement with no trivia; the parser attaches it once the file is read.
    #[must_use]
    pub fn new(kind: StmtKind, span: Span) -> Self {
        Self {
            kind,
            span,
            trivia: Trivia::NONE,
        }
    }

    /// The expressions directly in it, in source order: its values and targets, an
    /// `if` chain's conditions, a `match`'s value, a `for`'s iterated value, a
    /// `parallel`'s `max` and a `with`'s scope; never those of its blocks' statements.
    #[must_use]
    pub fn exprs(&self) -> Vec<&Expr> {
        match &self.kind {
            StmtKind::Let { value, .. }
            | StmtKind::LetMany { value, .. }
            | StmtKind::Expr(value) => {
                vec![value]
            }
            StmtKind::Assign { target, value, .. } => vec![target, value],
            StmtKind::AssignMany { targets, value } => {
                targets.iter().chain(std::iter::once(value)).collect()
            }
            StmtKind::Return(values) => values.iter().collect(),
            StmtKind::If(stmt) => stmt.conds(),
            StmtKind::Match(stmt) => vec![&stmt.value],
            StmtKind::For(stmt) => stmt.head.iter.exprs(),
            StmtKind::Parallel { max, body } => parallel_head(max.as_ref(), body),
            StmtKind::With { scope, .. } => vec![scope],
            StmtKind::Jailed { jail, .. } => vec![jail],
            StmtKind::Shell(line) => line.exprs().collect(),
            StmtKind::Break | StmtKind::Continue | StmtKind::Block(_) | StmtKind::Decl(_) => {
                Vec::new()
            }
        }
    }

    /// Hands `visit` this statement, then every statement nested in its blocks and arms, in
    /// source order. A proc written inline in an expression is not entered.
    pub(crate) fn each<'a>(&'a self, visit: &mut impl FnMut(&'a Self)) {
        visit(self);
        match &self.kind {
            StmtKind::If(stmt) => stmt.each(visit),
            StmtKind::Match(stmt) => {
                for arm in &stmt.arms {
                    arm.body.each(visit);
                }
            }
            StmtKind::For(stmt) => stmt.body.each(visit),
            StmtKind::Parallel {
                body: ParallelBody::For(stmt),
                ..
            } => stmt.body.each(visit),
            StmtKind::Parallel {
                body: ParallelBody::Block(block),
                ..
            }
            | StmtKind::With { body: block, .. }
            | StmtKind::Jailed { body: block, .. }
            | StmtKind::Block(block) => block.each(visit),
            StmtKind::Let { .. }
            | StmtKind::LetMany { .. }
            | StmtKind::Assign { .. }
            | StmtKind::AssignMany { .. }
            | StmtKind::Return(_)
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Expr(_)
            | StmtKind::Shell(_)
            | StmtKind::Decl(_) => {}
        }
    }

    /// [`Stmt::exprs`], to change.
    pub fn exprs_mut(&mut self) -> Vec<&mut Expr> {
        match &mut self.kind {
            StmtKind::Let { value, .. }
            | StmtKind::LetMany { value, .. }
            | StmtKind::Expr(value) => {
                vec![value]
            }
            StmtKind::Assign { target, value, .. } => vec![target, value],
            StmtKind::AssignMany { targets, value } => {
                targets.iter_mut().chain(std::iter::once(value)).collect()
            }
            StmtKind::Return(values) => values.iter_mut().collect(),
            StmtKind::If(stmt) => stmt.conds_mut(),
            StmtKind::Match(stmt) => vec![&mut stmt.value],
            StmtKind::For(stmt) => stmt.head.iter.exprs_mut(),
            StmtKind::Parallel { max, body } => parallel_head_mut(max.as_mut(), body),
            StmtKind::With { scope, .. } => vec![scope],
            StmtKind::Jailed { jail, .. } => vec![jail],
            StmtKind::Shell(line) => line.exprs_mut().collect(),
            StmtKind::Break | StmtKind::Continue | StmtKind::Block(_) | StmtKind::Decl(_) => {
                Vec::new()
            }
        }
    }
}

/// One name of a destructuring `a, mut b := f()` (reference §4.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LetName {
    /// The `mut` that lets the local change.
    pub mutable: Option<Span>,
    /// The name; `_` drops its value.
    pub name: Ident,
}

/// The statements of reference §4.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StmtKind {
    /// `name := value`, or `name: T = value` when `ty` is set (reference §4.3).
    Let {
        /// The `mut` that lets the local change.
        mutable: Option<Span>,
        /// The new local.
        name: Ident,
        /// Its written type, if it has one.
        ty: Option<Type>,
        /// Its value.
        value: Expr,
    },
    /// `a, b := value` (reference §4.3): one new local per value; `_` drops one.
    LetMany {
        /// The new locals, in order; a `_` drops its value.
        names: Vec<LetName>,
        /// The multi-value call.
        value: Expr,
    },
    /// `target = value`, where `target` is a name followed by fields and indexes. A
    /// `target += value` or any other `<op>=` is read only to report it (reference §4.4).
    Assign {
        /// What is assigned.
        target: Expr,
        /// `=`, or the operator written before it.
        op: AssignOp,
        /// The new value.
        value: Expr,
    },
    /// `a, b = value` (reference §4.4): each target as for `=`; `_` drops one.
    AssignMany {
        /// What is assigned, in order.
        targets: Vec<Expr>,
        /// The multi-value call.
        value: Expr,
    },
    /// `if … { } else …`.
    If(IfStmt),
    /// `match value { pattern => statement … }` (reference §4.14).
    Match(MatchStmt),
    /// `for binds in iter { }`.
    For(ForStmt),
    /// `parallel { }` or `parallel for …`, with an optional `(max=N)`.
    Parallel {
        /// `N` in `(max=N)`.
        max: Option<Expr>,
        /// The branches.
        body: ParallelBody,
    },
    /// `with scope { }`.
    With {
        /// The scope expression.
        scope: Expr,
        /// The statements run inside it.
        body: Block,
    },
    /// `jailed NAME { }` (reference §8.2): the block runs inside the declared jail.
    Jailed {
        /// The jail's name: a bare or package-qualified name.
        jail: Expr,
        /// The statements run inside it.
        body: Block,
    },
    /// `return`, `return value` or `return a, b`.
    Return(Vec<Expr>),
    /// `break`
    Break,
    /// `continue`
    Continue,
    /// A bare `{ }`.
    Block(Block),
    /// An expression statement: a call, which the checker enforces.
    Expr(Expr),
    /// A `$` line run as a statement (reference §4.10).
    Shell(ShellLine),
    /// A local `name :: value` (reference §5.4). Boxed, so no statement grows; its
    /// trivia is the statement's, and the inner [`Decl::trivia`] stays empty.
    Decl(Box<Decl>),
}

/// An assignment operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOp {
    /// `=`
    Set,
    /// `+=`, `-=`, `*=`, `/=`, `&&=`, `||=` or `??=`: not in the language, read only so the
    /// checker can say so at the operator.
    Compound {
        /// The operator before the `=`.
        op: BinaryOp,
        /// The whole operator, `=` included.
        span: Span,
    },
}

impl fmt::Display for AssignOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Set => f.write_str("="),
            Self::Compound { op, .. } => write!(f, "{}=", op.as_str()),
        }
    }
}

/// `if cond { } [else …]`: a statement, or a value where an expression stands
/// ([`ExprKind::If`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IfStmt {
    /// The condition; when `pattern` is set, the value the pattern tests.
    pub cond: Expr,
    /// The head pattern of `if pattern := value { }` (reference §4.5): the block runs when it
    /// takes the value, and binds its names there alone. `None` for a plain condition.
    pub pattern: Option<Pattern>,
    /// The block run when it holds.
    pub then: Block,
    /// The `else if` or `else` after it.
    pub else_: Option<Else>,
    /// From `if` to the last block's `}`.
    pub span: Span,
}

impl IfStmt {
    /// The names the head pattern binds in `then`, or nothing for a plain condition.
    #[must_use]
    pub fn bindings(&self) -> Vec<&Ident> {
        self.pattern
            .as_ref()
            .map_or_else(Vec::new, Pattern::bindings)
    }

    /// Hands `visit` each statement in its blocks and every one nested in them.
    fn each<'a>(&'a self, visit: &mut impl FnMut(&'a Stmt)) {
        self.then.each(visit);
        match &self.else_ {
            Some(Else::If(next)) => next.each(visit),
            Some(Else::Block(block)) => block.each(visit),
            None => {}
        }
    }

    /// The conditions of its chain, in order.
    fn conds(&self) -> Vec<&Expr> {
        let mut conds = vec![&self.cond];
        if let Some(Else::If(next)) = &self.else_ {
            conds.extend(next.conds());
        }
        conds
    }

    fn conds_mut(&mut self) -> Vec<&mut Expr> {
        let mut conds = vec![&mut self.cond];
        if let Some(Else::If(next)) = &mut self.else_ {
            conds.extend(next.conds_mut());
        }
        conds
    }

    /// Whether its chain ends in a plain `else { }`, so one of its blocks always runs.
    #[must_use]
    pub fn ends_in_else(&self) -> bool {
        match &self.else_ {
            Some(Else::If(next)) => next.ends_in_else(),
            Some(Else::Block(_)) => true,
            None => false,
        }
    }
}

/// What follows `else`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Else {
    /// `else if …`.
    If(Box<IfStmt>),
    /// `else { }`.
    Block(Block),
}

/// `match value { arms }` (reference §4.14): a statement, or a value where an expression
/// stands ([`ExprKind::Match`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchStmt {
    /// The value matched.
    pub value: Expr,
    /// The arms, in order: the first whose pattern takes the value runs.
    pub arms: Vec<MatchArm>,
    /// From `match` to the closing `}`.
    pub span: Span,
    /// The comments and blank lines before its closing `}`.
    pub end: Trivia,
}

/// `pattern => statement`, one arm of a `match`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchArm {
    /// What the arm takes.
    pub pattern: Pattern,
    /// The `if` condition after the pattern: the arm runs only when it holds. It sees the
    /// pattern's names.
    pub guard: Option<Expr>,
    /// What it runs: one statement, a `{ … }` block for several.
    pub body: Stmt,
    /// From the pattern to the end of the statement.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
}

/// A match arm's pattern (reference §4.14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    /// Which pattern.
    pub kind: PatternKind,
    /// The pattern's span.
    pub span: Span,
}

impl Pattern {
    /// The names the pattern binds, in order: `v` of `Ok(v)` or `Err(v)`, `why` and `code`
    /// of `Failed(why, code)`, the `e` of `mut e`; a `_` binds nothing. A bare word with no
    /// `mut` is not among them, as it binds only when it names no member (see
    /// [`bare_word`](Self::bare_word)).
    #[must_use]
    pub fn bindings(&self) -> Vec<&Ident> {
        self.bound_places()
            .into_iter()
            .filter_map(|place| place.name())
            .collect()
    }

    /// The places that bind a name, in order, each with the `mut` it was written with.
    #[must_use]
    pub fn bound_places(&self) -> Vec<&PatternPlace> {
        match &self.kind {
            PatternKind::Member {
                places: Some(places),
                ..
            } => places
                .iter()
                .filter(|place| place.name().is_some())
                .collect(),
            PatternKind::Bind(place) => vec![place],
            PatternKind::Member { places: None, .. } | PatternKind::Any | PatternKind::Error => {
                Vec::new()
            }
        }
    }

    /// The word of a pattern that is a bare name, `Low` or `e`: a member of the matched
    /// type, or, as the last arm and when it names no member, the whole value bound
    /// (reference §4.14). Which of them it is, only the resolver can tell.
    #[must_use]
    pub fn bare_word(&self) -> Option<&Ident> {
        match &self.kind {
            PatternKind::Member { name, places: None } => Some(name),
            _ => None,
        }
    }
}

impl MatchStmt {
    /// The names `arm` of the match may bind: its pattern's, and the bare word of the last
    /// arm, which binds the whole value when it names no member. For a reader with no types
    /// and no enums, which takes the name as bound.
    #[must_use]
    pub fn may_bind(&self, index: usize) -> Vec<&Ident> {
        let Some(arm) = self.arms.get(index) else {
            return Vec::new();
        };
        let mut names = arm.pattern.bindings();
        if index + 1 == self.arms.len() {
            names.extend(arm.pattern.bare_word());
        }
        names
    }
}

/// The patterns of a match arm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternKind {
    /// `Member`, an enum value, or `Member(a, _)`, one that carries values, each bound by
    /// its place: a result's `Ok(v)` and `Err(e)` among them.
    Member {
        /// The member's name.
        name: Ident,
        /// The places, `None` for `Member` alone.
        places: Option<Vec<PatternPlace>>,
    },
    /// `_`: every case no arm above it takes.
    Any,
    /// `mut e`: every case no arm above it takes, the value bound whole to a name the arm
    /// may change. Written without the `mut`, as `e`, a last arm's bare word reads as a
    /// [`Member`](Self::Member) until the resolver finds it names no member.
    Bind(PatternPlace),
    /// Stands in for an arm that could not be read; the error is already reported, and
    /// it takes every case, so none is reported missing.
    Error,
}

/// One place of a member pattern: `why`, `_` or `1` of `Failed(why, 1)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternPlace {
    /// The `mut` that lets the arm change what it binds.
    pub mutable: Option<Span>,
    /// What the place does with the value it holds.
    pub kind: PlaceKind,
    /// The place's span.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
}

impl PatternPlace {
    /// The name the place binds; `None` for `_` and for a literal.
    #[must_use]
    pub fn name(&self) -> Option<&Ident> {
        match &self.kind {
            PlaceKind::Bind(name) => Some(name),
            PlaceKind::Skip | PlaceKind::Literal(_) => None,
        }
    }
}

/// What a [`PatternPlace`] does with the value it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceKind {
    /// A name: binds the value.
    Bind(Ident),
    /// `_`: takes any value and binds nothing.
    Skip,
    /// A literal: the arm takes the value only when it equals this (reference §4.14).
    Literal(Expr),
}

/// `with scope { }` where a value stands; as a statement it is [`StmtKind::With`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithExpr {
    /// The scope expression.
    pub scope: Expr,
    /// The statements run inside it, the last giving the value.
    pub body: Block,
}

/// `jailed NAME { }` where a value stands; as a statement it is [`StmtKind::Jailed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JailedExpr {
    /// The jail's name.
    pub jail: Expr,
    /// The statements run inside it, the last giving the value.
    pub body: Block,
}

/// `parallel { }` or `parallel for …` where a value stands; as a statement it is
/// [`StmtKind::Parallel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParallelExpr {
    /// `N` in `(max=N)`.
    pub max: Option<Expr>,
    /// The branches.
    pub body: ParallelBody,
}

/// The expressions a `parallel` writes before its branches: `max`, then a `for`'s iterated
/// value.
fn parallel_head<'a>(max: Option<&'a Expr>, body: &'a ParallelBody) -> Vec<&'a Expr> {
    let head = match body {
        ParallelBody::For(stmt) => stmt.head.iter.exprs(),
        ParallelBody::Block(_) => Vec::new(),
    };
    max.into_iter().chain(head).collect()
}

/// [`parallel_head`], to change.
fn parallel_head_mut<'a>(
    max: Option<&'a mut Expr>,
    body: &'a mut ParallelBody,
) -> Vec<&'a mut Expr> {
    let head = match body {
        ParallelBody::For(stmt) => stmt.head.iter.exprs_mut(),
        ParallelBody::Block(_) => Vec::new(),
    };
    max.into_iter().chain(head).collect()
}

/// `for binds in iter { }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForStmt {
    /// The head.
    pub head: ForHead,
    /// The loop body.
    pub body: Block,
    /// From `for` to the body's `}`.
    pub span: Span,
}

/// The branches of a `parallel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParallelBody {
    /// `parallel { }`: each statement is a branch.
    Block(Block),
    /// `parallel for …`: each iteration is a branch. Boxed, so a `parallel { }` does
    /// not carry a loop's size.
    For(Box<ForStmt>),
}

/// An expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expr {
    /// Which expression.
    pub kind: ExprKind,
    /// The expression's span.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
}

impl Expr {
    /// An expression with no trivia; the parser attaches it once the file is read.
    #[must_use]
    pub fn new(kind: ExprKind, span: Span) -> Self {
        Self {
            kind,
            span,
            trivia: Trivia::NONE,
        }
    }

    /// Whether it is the discard `_` (reference §1.4), as the whole of a target.
    #[must_use]
    pub fn is_discard(&self) -> bool {
        matches!(&self.kind, ExprKind::Name(name) if name == "_")
    }

    /// A call to the prelude's `fail` (reference §4.9), which ends the run: `Some` with
    /// the reason, if one is given, when this is `fail(…)`, parentheses stripped. It reads
    /// the call as written: no local or parameter is named `fail` (§12.6), so a `fail(…)` is
    /// always the prelude's.
    #[must_use]
    #[expect(
        clippy::option_option,
        reason = "`None` is no `fail` call and `Some(None)` is `fail()` with no reason"
    )]
    pub fn fail_call(&self) -> Option<Option<&Self>> {
        match &self.kind {
            ExprKind::Paren(inner) => inner.fail_call(),
            ExprKind::Call { callee, args } if matches!(&callee.kind, ExprKind::Name(name) if name == "fail") => {
                Some(args.first().map(|arg| &arg.value))
            }
            _ => None,
        }
    }

    /// Whether it is a call whose first argument a `|>` hands in (reference §3.8).
    #[must_use]
    pub fn is_piped_call(&self) -> bool {
        matches!(&self.kind, ExprKind::Call { args, .. } if piped_args(args) == 1)
    }

    /// The expressions directly inside it, in source order. For an `if`, `match` or
    /// `with` value, its conditions, value or scope only, never the statements of its
    /// blocks, which [`Stmt::exprs`] reaches.
    #[must_use]
    pub fn subexprs(&self) -> Vec<&Self> {
        match &self.kind {
            ExprKind::List(items) => items.iter().collect(),
            ExprKind::Map(entries) => entries.iter().map(|entry| &entry.value).collect(),
            ExprKind::StructLit { fields, .. } => fields.iter().map(|field| &field.value).collect(),
            ExprKind::Paren(inner)
            | ExprKind::Ask(inner)
            | ExprKind::Unary { operand: inner, .. }
            | ExprKind::Field { base: inner, .. } => vec![inner],
            ExprKind::Binary { lhs, rhs, .. }
            | ExprKind::Index {
                base: lhs,
                index: rhs,
            } => vec![lhs, rhs],
            ExprKind::Call { callee, args } => {
                // A piped first argument is written before the callee.
                let (piped, rest) = args.split_at(piped_args(args));
                piped
                    .iter()
                    .map(|arg| &arg.value)
                    .chain(std::iter::once(&**callee))
                    .chain(rest.iter().map(|arg| &arg.value))
                    .collect()
            }
            ExprKind::Str(lit) => lit.interps().collect(),
            ExprKind::Shell(line) => line.exprs().collect(),
            ExprKind::If(stmt) => stmt.conds(),
            ExprKind::Match(stmt) => vec![&stmt.value],
            ExprKind::With(with) => vec![&with.scope],
            ExprKind::Jailed(jailed) => vec![&jailed.jail],
            ExprKind::Parallel(parallel) => parallel_head(parallel.max.as_ref(), &parallel.body),
            // The body is a block of its own: [`Stmt::exprs`] does not reach it either.
            ExprKind::Proc(_)
            | ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Duration { .. }
            | ExprKind::Bool(_)
            | ExprKind::Nil
            | ExprKind::SelfRef
            | ExprKind::Name(_)
            | ExprKind::Type(_)
            | ExprKind::Types(_)
            | ExprKind::Error => Vec::new(),
        }
    }

    /// Calls `visit` on each of [`Expr::subexprs`], in its order. A list, a map and a struct
    /// literal, which a file may write by the hundred thousand, are walked in place; a walk of
    /// them makes no list of the parts of each.
    pub fn each_subexpr<'s>(&'s self, mut visit: impl FnMut(&'s Self)) {
        match &self.kind {
            ExprKind::List(items) => {
                for item in items {
                    visit(item);
                }
            }
            ExprKind::Map(entries) => {
                for entry in entries {
                    visit(&entry.value);
                }
            }
            ExprKind::StructLit { fields, .. } => {
                for field in fields {
                    visit(&field.value);
                }
            }
            _ => {
                for sub in self.subexprs() {
                    visit(sub);
                }
            }
        }
    }

    /// [`Expr::subexprs`], to change.
    pub fn subexprs_mut(&mut self) -> Vec<&mut Self> {
        match &mut self.kind {
            ExprKind::List(items) => items.iter_mut().collect(),
            ExprKind::Map(entries) => entries.iter_mut().map(|entry| &mut entry.value).collect(),
            ExprKind::StructLit { fields, .. } => {
                fields.iter_mut().map(|field| &mut field.value).collect()
            }
            ExprKind::Paren(inner)
            | ExprKind::Ask(inner)
            | ExprKind::Unary { operand: inner, .. }
            | ExprKind::Field { base: inner, .. } => vec![inner],
            ExprKind::Binary { lhs, rhs, .. }
            | ExprKind::Index {
                base: lhs,
                index: rhs,
            } => vec![lhs, rhs],
            ExprKind::Call { callee, args } => {
                let at = piped_args(args);
                let (piped, rest) = args.split_at_mut(at);
                piped
                    .iter_mut()
                    .map(|arg| &mut arg.value)
                    .chain(std::iter::once(&mut **callee))
                    .chain(rest.iter_mut().map(|arg| &mut arg.value))
                    .collect()
            }
            ExprKind::Str(lit) => lit.interps_mut().collect(),
            ExprKind::Shell(line) => line.exprs_mut().collect(),
            ExprKind::If(stmt) => stmt.conds_mut(),
            ExprKind::Match(stmt) => vec![&mut stmt.value],
            ExprKind::With(with) => vec![&mut with.scope],
            ExprKind::Jailed(jailed) => vec![&mut jailed.jail],
            ExprKind::Parallel(parallel) => {
                parallel_head_mut(parallel.max.as_mut(), &mut parallel.body)
            }
            ExprKind::Proc(_)
            | ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Duration { .. }
            | ExprKind::Bool(_)
            | ExprKind::Nil
            | ExprKind::SelfRef
            | ExprKind::Name(_)
            | ExprKind::Type(_)
            | ExprKind::Types(_)
            | ExprKind::Error => Vec::new(),
        }
    }

    /// This expression with every parenthesis around it stripped: `((SITES))` is `SITES`.
    #[must_use]
    pub fn unparen(&self) -> &Self {
        match &self.kind {
            ExprKind::Paren(inner) => inner.unparen(),
            _ => self,
        }
    }

    /// The key an index spells when it is a literal, parentheses stripped: `"web-ui"`
    /// and `("web-ui")` are, a computed, interpolated or name-taken key (`SITES[KEY]`)
    /// is not.
    #[must_use]
    pub fn literal_key(&self) -> Option<String> {
        match &self.unparen().kind {
            ExprKind::Str(lit) => lit.plain(),
            _ => None,
        }
    }

    /// The position an index spells when it is a literal int, parentheses stripped: `2`,
    /// `-1` and `(-1)` are, a computed or name-taken index (`PORTS[N]`) is not.
    #[must_use]
    pub fn literal_index(&self) -> Option<i64> {
        match &self.unparen().kind {
            ExprKind::Int(n) => Some(*n),
            ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => match &operand.unparen().kind {
                ExprKind::Int(n) => n.checked_neg(),
                _ => None,
            },
            _ => None,
        }
    }

    /// The root of a literal path, with its name: a name, then only literal-key or
    /// literal-index indexes and `.field` members (`SITES["blog"]["dir"]`,
    /// `SITES["web-ui"]`, `PORTS[0]`, `AFKD_REPO.path`). Off a constant every key and
    /// index along one is checked at load, and one the constant does not have is a load
    /// error (reference §3.6). The value decides, not the
    /// spelling: parentheses around the root, a part of the path or a key are seen
    /// through, so `(SITES["blog"])["dir"]` is one too. `None` for a
    /// computed or name-taken key or index and for any other root: a call, a map or list
    /// literal, `self`.
    #[must_use]
    pub fn literal_path_root(&self) -> Option<(&Self, &str)> {
        let expr = self.unparen();
        match &expr.kind {
            ExprKind::Name(name) => Some((expr, name)),
            ExprKind::Field { base, .. } => base.literal_path_root(),
            ExprKind::Index { base, index }
                if index.literal_key().is_some() || index.literal_index().is_some() =>
            {
                base.literal_path_root()
            }
            _ => None,
        }
    }
}

/// The expressions of reference §3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprKind {
    /// An integer literal.
    Int(i64),
    /// A float literal.
    Float(Float),
    /// A duration literal.
    Duration {
        /// The literal's length in `unit`: `1h30m` is 90.
        value: u64,
        /// The smallest unit written.
        unit: DurationUnit,
    },
    /// A `"…"` or backtick string.
    Str(StrLit),
    /// `true` or `false`.
    Bool(bool),
    /// `nil`, the value of a `T?` that holds nothing (reference §2.6).
    Nil,
    /// `self`.
    SelfRef,
    /// A name: a local, constant, definition or namespace.
    Name(String),
    /// `[ a, b ]`.
    List(Vec<Expr>),
    /// `{ key: value }`.
    Map(Vec<MapEntry>),
    /// `Name{ field: value }`, a struct literal (reference §2.5).
    StructLit {
        /// The struct's name: `Repo`, `shared.Repo`; boxed, so no expression grows.
        name: Box<QName>,
        /// The types written in brackets after the name, `Bag[int]{ … }`; none when the
        /// literal writes none.
        types: Vec<Type>,
        /// The fields, in source order.
        fields: Vec<FieldInit>,
    },
    /// `( expr )`, kept so the tree records the grouping as written.
    Paren(Box<Expr>),
    /// `-x` or `!x`.
    Unary {
        /// The operator.
        op: UnaryOp,
        /// Its operand.
        operand: Box<Expr>,
    },
    /// `lhs op rhs`.
    Binary {
        /// The operator.
        op: BinaryOp,
        /// The operator's span.
        op_span: Span,
        /// The left side.
        lhs: Box<Expr>,
        /// The right side.
        rhs: Box<Expr>,
    },
    /// `base.member`.
    Field {
        /// What the member is read from.
        base: Box<Expr>,
        /// The member.
        member: Member,
    },
    /// `base[index]`.
    Index {
        /// What is indexed.
        base: Box<Expr>,
        /// The index.
        index: Box<Expr>,
    },
    /// `callee(args)`: a proc's or a function's call, or an agent's or a session's with
    /// its prompt (reference §7.3), which only the checker tells apart.
    Call {
        /// What is called.
        callee: Box<Expr>,
        /// The arguments, in order.
        args: Vec<Arg>,
    },
    /// `ask call` (reference §7.3): the call to an agent or a session that runs it. The
    /// span runs from the keyword to the operand's end. The operand is the call read as
    /// far as its first argument list; the checker reports one that is no call to an agent
    /// or a session.
    Ask(Box<Expr>),
    /// A `$` command as a value (reference §4.10): the whole right side of a `:=`, `=`
    /// or `return`; an `afkd.Process_Result`.
    Shell(ShellLine),
    /// A type written as a call's argument where it is not also an expression (reference
    /// §3.7): `list[Row?]`.
    Type(Box<Type>),
    /// The types in the brackets of a call of a proc that takes type parameters, where
    /// they are two or more (reference §6.7): `pair[int, str](…)`. One type is an
    /// [`ExprKind::Type`] or the expression that spells it.
    Types(Vec<Type>),
    /// `if … { } else { }` where a value stands (reference §4.5): the value of the branch
    /// that runs. Boxed, so no expression grows.
    If(Box<IfStmt>),
    /// `match value { arms }` where a value stands (reference §4.14): the value of the arm
    /// that runs.
    Match(Box<MatchStmt>),
    /// `with scope { }` where a value stands (reference §4.12): its block's value, given
    /// once the scope is torn down.
    With(Box<WithExpr>),
    /// `jailed NAME { }` where a value stands (reference §8.2): its block's value.
    Jailed(Box<JailedExpr>),
    /// `parallel { }` or `parallel for …` where a value stands (reference §4.11): one value
    /// per branch, or a list for a `for`.
    Parallel(Box<ParallelExpr>),
    /// `proc(params) -> T { body }` written where a value stands (reference §6.4): a proc
    /// with no name, made when the code runs, which copies in the locals it reads. Boxed,
    /// so no expression grows.
    Proc(Box<Proc>),
    /// Stands in for what could not be parsed; the error is already reported.
    Error,
}

/// A unary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOp {
    /// `-`
    Neg,
    /// `!`
    Not,
}

impl UnaryOp {
    /// The operator's spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Neg => "-",
            Self::Not => "!",
        }
    }
}

/// A binary operator (reference §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOp {
    /// `||`
    Or,
    /// `&&`
    And,
    /// `==`
    Eq,
    /// `!=`
    Ne,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
    /// `in`
    In,
    /// `??`
    Coalesce,
    /// `+`
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `/`
    Div,
}

impl BinaryOp {
    /// The operator's spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Or => "||",
            Self::And => "&&",
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
            Self::In => "in",
            Self::Coalesce => "??",
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
        }
    }

    /// Whether this is one of the comparison level's operators, which never chain.
    #[must_use]
    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            Self::Eq | Self::Ne | Self::Lt | Self::Le | Self::Gt | Self::Ge | Self::In
        )
    }
}

/// What follows the `.` of a field access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Member {
    /// `.name`
    Name(Ident),
    /// `.1`, one of a service's instance copies (reference §10.6).
    Copy {
        /// The copy's index.
        index: i64,
        /// The index's span.
        span: Span,
    },
}

/// One call argument, positional or `name=value`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arg {
    /// The name of a named argument.
    pub name: Option<Ident>,
    /// The `mut` that passes the variable itself, to a `mut` parameter.
    pub mutable: Option<Span>,
    /// The value.
    pub value: Expr,
    /// From the name, or the `mut`, or the value, to the value's end.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
    /// The `|>` that hands this value in as the call's first argument (reference §3.8), whose
    /// value is written before the callee: `x |> f(a)` is `f(x, a)`.
    pub pipe: Option<Span>,
}

/// How many of a call's `args` are written before its callee: its first when piped.
fn piped_args(args: &[Arg]) -> usize {
    usize::from(args.first().is_some_and(|arg| arg.pipe.is_some()))
}

/// `key: value` in a map literal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapEntry {
    /// The key.
    pub key: MapKey,
    /// The value.
    pub value: Expr,
    /// From the key to the value's end.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
}

/// `field: value`, or `field` alone, in a struct literal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldInit {
    /// The field's name.
    pub name: Ident,
    /// Its value.
    pub value: Expr,
    /// Whether it is `name` alone, whose `value` is that name.
    pub short: bool,
    /// From the name to the value's end.
    pub span: Span,
    /// Its comments and the blank lines before it.
    pub trivia: Trivia,
}

/// A map key: literal, never looked up (reference §1.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapKey {
    /// The key's text.
    pub name: String,
    /// Written as a string rather than a bare identifier.
    pub quoted: bool,
    /// The key's span, quotes included.
    pub span: Span,
}

/// A string-like literal: a `"…"` string, a backtick string or a `$` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrLit {
    /// Which of the three forms.
    pub kind: StrKind,
    /// Text and interpolations, in order.
    pub parts: Vec<StrPart>,
    /// The literal's span: quotes, fences or `$` included.
    pub span: Span,
}

impl StrLit {
    /// Each `#{…}`'s expression, in order.
    pub fn interps(&self) -> impl Iterator<Item = &Expr> {
        self.parts.iter().filter_map(|part| match part {
            StrPart::Interp(value) => Some(value),
            StrPart::Text(_) => None,
        })
    }

    /// [`StrLit::interps`], to change.
    pub fn interps_mut(&mut self) -> impl Iterator<Item = &mut Expr> {
        self.parts.iter_mut().filter_map(|part| match part {
            StrPart::Interp(value) => Some(value),
            StrPart::Text(_) => None,
        })
    }

    /// The text, if nothing in it interpolates.
    #[must_use]
    pub fn plain(&self) -> Option<String> {
        self.parts
            .iter()
            .map(|part| match part {
                StrPart::Text(text) => Some(text.as_str()),
                StrPart::Interp(_) => None,
            })
            .collect()
    }
}

/// A `$` line (reference §4.10): its command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellLine {
    /// The command. Its span is the whole line from the `$`.
    pub command: StrLit,
    /// The quote each `#{…}` of the command stands in, in order: `None` for one whose place
    /// the parser refused, which is a load error.
    pub quotes: Vec<Option<Quote>>,
}

impl ShellLine {
    /// Its command's interpolations, in the order they run.
    pub fn exprs(&self) -> impl Iterator<Item = &Expr> {
        self.command.interps()
    }

    /// [`ShellLine::exprs`], to change.
    pub fn exprs_mut(&mut self) -> impl Iterator<Item = &mut Expr> {
        self.command.interps_mut()
    }
}

/// The three string-like forms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrKind {
    /// `"…"`
    Quoted,
    /// A backtick string.
    Fenced,
    /// A `$` line's command text.
    Shell,
}

/// A piece of a [`StrLit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StrPart {
    /// Literal text, escapes resolved.
    Text(String),
    /// A `#{…}`'s expression.
    Interp(Expr),
}

/// One `//` or `/* */` comment, kept for a printer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    /// The comment as written, `//` or `/* */` included: a line comment without its
    /// CRLF's `\r`, a block comment with the pairs nested in it.
    pub text: String,
    /// Where it was written.
    pub span: Span,
    /// The blank lines between it and what comes before it, uncapped.
    pub blank_lines: u32,
}

/// The text of `///` line `comment`: the comment without the `///`, one space after it and
/// its trailing blanks (reference §1.2).
pub(crate) fn doc_text(comment: &Comment) -> &str {
    let line = &comment.text["///".len()..];
    let line = line.strip_prefix(' ').unwrap_or(line);
    line.trim_end_matches([' ', '\t'])
}

/// The text of the `///` line comments `run`, each written as [`doc_text`] writes it and
/// joined with `\n`; `None` for an empty run.
pub(crate) fn join_doc(run: &[Comment]) -> Option<String> {
    if run.is_empty() {
        return None;
    }
    let lines: Vec<&str> = run.iter().map(doc_text).collect();
    Some(lines.join("\n"))
}

/// The comments and blank lines the parser keeps on a node, for `afk fmt`. A node
/// without any holds nothing, so an ordinary tree allocates none of it.
///
/// Each comment of the file is on exactly one node:
/// - one after code on its line (a block comment mid-line included) **trails** the
///   outermost node that code ends, a `,` or `;` after it skipped: `x := 1 // why`
///   trails the statement, `} // why` the `if` whose block it closes;
/// - one on a line of its own **leads** the outermost node starting at the next token,
///   so one right after an opener, `if x { // why`, leads the first statement;
/// - one before a closing `}` of a [`Body`], [`Block`], [`StructDecl`] or
///   [`EnumDecl`], or before the end of the file, leads that `end`;
/// - one before any other closer, a `]`, a `)` or a map or struct literal's `}`,
///   trails the last item;
/// - anything else, such as a comment before an operator, trails the innermost node
///   it sits in.
///
/// The last run of `///` lines leading a declaration of any kind, a struct field or an
/// enum member, with no blank line inside it or after it, is
/// also that node's description ([`Trivia::description`]; a proc's stops at its first tag).
/// The run of `///` lines opening the leading comments of the file's first import or
/// declaration, with no blank line inside it and one after it, is the file's description
/// instead ([`Trivia::header_lines`]; it takes no tags).
///
/// Blank lines are counted per gap, uncapped: before each comment, before each line's
/// outermost node and before each `end`. A blank line anywhere else, inside an
/// expression, before an operator or before a list's closer, is not kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trivia(Option<Box<TriviaData>>);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct TriviaData {
    leading: Vec<Comment>,
    blank_lines: u32,
    trailing: Vec<Comment>,
}

impl Trivia {
    /// No comments and no blank lines.
    pub const NONE: Self = Self(None);

    /// The comments on the lines before the node, in order.
    #[must_use]
    pub fn leading(&self) -> &[Comment] {
        self.0.as_deref().map_or(&[], |data| &data.leading)
    }

    /// The comments after the node, on its last line or inside it, in order.
    #[must_use]
    pub fn trailing(&self) -> &[Comment] {
        self.0.as_deref().map_or(&[], |data| &data.trailing)
    }

    /// The blank lines between the node and its last leading comment, or whatever
    /// comes before it.
    #[must_use]
    pub fn blank_lines(&self) -> u32 {
        self.0.as_deref().map_or(0, |data| data.blank_lines)
    }

    /// Whether there is nothing here.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// The description the leading comments give the node (reference §1.2): the
    /// [`doc_lines`](Self::doc_lines), each written as [`doc_text`] writes it and joined
    /// with `\n`. `None` where no such run leads it.
    pub(crate) fn description(&self) -> Option<String> {
        join_doc(self.doc_lines())
    }

    /// The run of `///` line comments opening the leading comments of the file's first
    /// import or declaration, with no blank line inside it and a blank line after it
    /// (reference §1.2); empty where no such run opens them. The blank line comes before
    /// the next leading comment, or before the node where the run is all of them.
    pub(crate) fn header_lines(&self) -> &[Comment] {
        let leading = self.leading();
        let len = leading
            .iter()
            .enumerate()
            .take_while(|&(at, comment)| {
                let doc = comment.text.starts_with("///") && !comment.text.starts_with("////");
                doc && (at == 0 || comment.blank_lines == 0)
            })
            .count();
        let closed = match leading.get(len) {
            Some(next) => next.blank_lines > 0,
            None => self.blank_lines() > 0,
        };
        if closed {
            &leading[..len]
        } else {
            &[]
        }
    }

    /// The last run of `///` line comments leading the node, with no blank line inside it
    /// or between it and the node (reference §1.2); empty where no such run leads it.
    pub(crate) fn doc_lines(&self) -> &[Comment] {
        if self.blank_lines() > 0 {
            return &[];
        }
        let leading = self.leading();
        let mut first = leading.len();
        while let Some(at) = first.checked_sub(1) {
            let comment = &leading[at];
            let doc = comment.text.starts_with("///") && !comment.text.starts_with("////");
            if !doc {
                break;
            }
            first = at;
            if comment.blank_lines > 0 {
                break;
            }
        }
        &leading[first..]
    }

    /// Appends a run of leading comments, growing the list once.
    pub(crate) fn extend_leading(&mut self, comments: impl ExactSizeIterator<Item = Comment>) {
        extend(&mut self.data().leading, comments);
    }

    /// Puts a run of leading comments before the ones here, for the comments of a node
    /// `afk fmt` takes out, which what comes next in its container now leads.
    pub(crate) fn prepend_leading(&mut self, comments: Vec<Comment>) {
        if !comments.is_empty() {
            self.data().leading.splice(0..0, comments);
        }
    }

    /// Appends a run of trailing comments, growing the list once.
    pub(crate) fn extend_trailing(&mut self, comments: impl ExactSizeIterator<Item = Comment>) {
        extend(&mut self.data().trailing, comments);
    }

    /// Takes the trailing comments out, for a node `afk fmt` rewrites into one that holds
    /// them elsewhere.
    pub(crate) fn take_trailing(&mut self) -> Vec<Comment> {
        let taken = self
            .0
            .as_deref_mut()
            .map_or_default(|data| mem::take(&mut data.trailing));
        self.settle();
        taken
    }

    /// Takes the leading comments out, as [`Self::take_trailing`] takes the trailing ones.
    pub(crate) fn take_leading(&mut self) -> Vec<Comment> {
        let taken = self
            .0
            .as_deref_mut()
            .map_or_default(|data| mem::take(&mut data.leading));
        self.settle();
        taken
    }

    /// Holds nothing at all again once every comment and blank line is gone, so it reads as
    /// the empty trivia of a node that never had any.
    fn settle(&mut self) {
        let empty = self.0.as_deref().is_some_and(|data| {
            data.leading.is_empty() && data.trailing.is_empty() && data.blank_lines == 0
        });
        if empty {
            self.0 = None;
        }
    }

    pub(crate) fn set_blank_lines(&mut self, blank_lines: u32) {
        if blank_lines > 0 || self.0.is_some() {
            self.data().blank_lines = blank_lines;
        }
    }

    /// Moves the trailing comments before the node, after its leading ones, for a node
    /// `afk fmt` rewrites into one nothing may follow on its line. The blank lines
    /// before the node now come before the first comment moved.
    pub(crate) fn lead_trailing(&mut self) {
        let Some(data) = self.0.as_deref_mut() else {
            return;
        };
        let mut moved = mem::take(&mut data.trailing);
        let Some(first) = moved.first_mut() else {
            return;
        };
        first.blank_lines = mem::take(&mut data.blank_lines);
        data.leading.append(&mut moved);
    }

    fn data(&mut self) -> &mut TriviaData {
        self.0.get_or_insert_with(Box::default)
    }
}

fn extend(list: &mut Vec<Comment>, comments: impl ExactSizeIterator<Item = Comment>) {
    list.reserve_exact(comments.len());
    list.extend(comments);
}

#[cfg(test)]
mod tests {
    use super::{DeclValue, Item, MatchStmt, PatternKind, StmtKind};
    use crate::parser::parse;

    /// The first `match` of the one proc `src` declares.
    fn first_match(src: &str) -> MatchStmt {
        let parsed = parse(src, &[]);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let Some(Item::Decl(decl)) = parsed.file.items.into_iter().next() else {
            panic!("no declaration in {src:?}");
        };
        let DeclValue::Proc(proc) = decl.value else {
            panic!("no proc in {src:?}");
        };
        match proc.body.stmts.into_iter().next().map(|stmt| stmt.kind) {
            Some(StmtKind::Match(stmt)) => stmt,
            other => panic!("no match in {other:?}"),
        }
    }

    #[test]
    fn a_mut_name_binds_the_name_with_its_mut() {
        let stmt = first_match(
            "p :: proc() {\n  match r {\n    Ok(v) => stop()\n    mut e => stop()\n  }\n}\n",
        );
        let pattern = &stmt.arms[1].pattern;
        assert!(matches!(pattern.kind, PatternKind::Bind(_)));
        let names: Vec<&str> = pattern.bindings().iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["e"]);
        let places = pattern.bound_places();
        assert_eq!(places.len(), 1);
        assert!(places[0].mutable.is_some());
        assert_eq!(places[0].name().map(|n| n.name.as_str()), Some("e"));
        // A word without `mut` is a member's until the resolver finds it names none.
        assert!(stmt.arms[0].pattern.bare_word().is_none());
    }

    #[test]
    fn a_bare_word_may_bind_only_in_the_last_arm() {
        let stmt =
            first_match("p :: proc() {\n  match r {\n    Low => stop()\n    e => stop()\n  }\n}\n");
        assert_eq!(stmt.arms[1].pattern.bindings().len(), 0);
        assert_eq!(
            stmt.arms[1].pattern.bare_word().map(|n| n.name.as_str()),
            Some("e")
        );
        assert_eq!(stmt.may_bind(0).len(), 0);
        let last: Vec<&str> = stmt.may_bind(1).iter().map(|n| n.name.as_str()).collect();
        assert_eq!(last, ["e"]);
    }
}
