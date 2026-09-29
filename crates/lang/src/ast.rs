//! The v2 syntax tree (lang-v2 §3-§8, grammar sketch §21.1).
//!
//! [`parse`](crate::parse) builds one [`File`] per config file. The tree is purely
//! syntactic: names are not resolved, types are not checked and settings are not
//! matched against a schema; those are the checker's (lang-v2 §21.2). Every node keeps
//! the byte [`Span`] it was parsed from, so a later phase can point a diagnostic at any
//! of them.
//!
//! Where the parser met an error it still builds the node, with
//! [`ExprKind::Error`] standing in for whatever could not be read, so the next phase
//! can walk a partial tree and report its own errors alongside the parser's.

use crate::diag::Span;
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
    /// The `package` line, if the file has one.
    pub package: Option<Package>,
    /// The `import` lines, in source order, a misplaced late one included.
    pub imports: Vec<Import>,
    /// Declarations, template `for`s and `daemon` blocks, in source order.
    pub items: Vec<Item>,
    /// The whole file.
    pub span: Span,
}

/// `package name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// The package's name.
    pub name: Ident,
    /// From `package` to the name.
    pub span: Span,
}

/// `import "name"` or `import "@scope/name" [as alias]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    /// The path as written, without quotes.
    pub path: String,
    /// The path string's span, quotes included.
    pub path_span: Span,
    /// A package or a plugin, by the path's leading `@`.
    pub kind: ImportKind,
    /// The `as` name.
    pub alias: Option<Ident>,
    /// From `import` to the path or alias.
    pub span: Span,
}

/// What an `import` names (lang-v2 §3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportKind {
    /// A package of the config tree: `import "shared"`.
    Package,
    /// An installed plugin: `import "@scope/name"`.
    Plugin,
}

/// One top-level item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// `name :: value`.
    Decl(Decl),
    /// A top-level `for` that stamps out declarations (lang-v2 §4.4).
    For(TemplateFor),
    /// The `daemon { … }` block (lang-v2 §17.1).
    Daemon(Daemon),
}

impl Item {
    /// The item's span.
    pub fn span(&self) -> Span {
        match self {
            Item::Decl(decl) => decl.span,
            Item::For(tfor) => tfor.span,
            Item::Daemon(daemon) => daemon.span,
        }
    }
}

/// `daemon { … }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Daemon {
    /// The settings.
    pub body: Body,
    /// From `daemon` to the closing `}`.
    pub span: Span,
}

/// `name :: value` or `name[index] :: value`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decl {
    /// The declared name.
    pub name: DeclName,
    /// The right side.
    pub value: DeclValue,
    /// From the name to the end of the value.
    pub span: Span,
}

/// A declaration's name, indexed inside a template `for`: `hooks[repo]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclName {
    /// The name.
    pub ident: Ident,
    /// The `[expr]` after it.
    pub index: Option<Expr>,
    /// From the name to the `]`, if any.
    pub span: Span,
}

/// What a declaration declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeclValue {
    /// A constant: any expression.
    Const(Expr),
    /// A `queue`, `sandbox`, `agent(kind)` or `service(kind)`.
    Def(Definition),
    /// A `proc`.
    Proc(Proc),
    /// A struct type: `struct { field: type, … }` (lang-v2 §5.8).
    Struct(StructDecl),
}

impl DeclValue {
    /// The value's span.
    pub fn span(&self) -> Span {
        match self {
            DeclValue::Const(expr) => expr.span,
            DeclValue::Def(def) => def.span,
            DeclValue::Proc(proc) => proc.span,
            DeclValue::Struct(decl) => decl.span,
        }
    }
}

/// A definition: its kind, the kind argument in parentheses, and its settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    /// `queue`, `sandbox`, `agent` or `service`.
    pub kind: DefKind,
    /// The kind word's span.
    pub kind_span: Span,
    /// `claude` in `agent(claude)`, `interval` in `service(interval)`.
    pub arg: Option<QName>,
    /// The settings; a bare `queue` has none.
    pub body: Option<Body>,
    /// From the kind word to the body's `}`, or to the `)` or kind word without one.
    pub span: Span,
}

/// The four definition kinds (lang-v2 §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefKind {
    /// `queue`
    Queue,
    /// `sandbox`
    Sandbox,
    /// `agent(kind)`
    Agent,
    /// `service(kind)`
    Service,
}

impl DefKind {
    /// The kind's spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            DefKind::Queue => "queue",
            DefKind::Sandbox => "sandbox",
            DefKind::Agent => "agent",
            DefKind::Service => "service",
        }
    }
}

/// `struct { field: type, … }` (lang-v2 §5.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructDecl {
    /// The fields, in order; the parser reports an empty list.
    pub fields: Vec<FieldDecl>,
    /// From `struct` to the closing `}`.
    pub span: Span,
}

/// One field of a struct: `name: type`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDecl {
    /// The field's name.
    pub name: Ident,
    /// Its type; `None` where the parser reported a `:=` default in its place.
    pub ty: Option<Type>,
    /// From the name to the end of the type.
    pub span: Span,
}

/// `proc(params) -> T { body }` (lang-v2 §8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    /// The parameters, in order.
    pub params: Vec<Param>,
    /// The `-> T` return type.
    pub ret: Option<Type>,
    /// The statements.
    pub body: Block,
    /// From `proc` to the body's `}`.
    pub span: Span,
}

/// A proc parameter: `name: T`, `name := default` or `name: T = default`, with an
/// optional leading `~` (lang-v2 §8.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    /// The `~` that makes it named-only.
    pub named_only: Option<Span>,
    /// The parameter's name.
    pub name: Ident,
    /// Its type, if written.
    pub ty: Option<Type>,
    /// Its default, if written.
    pub default: Option<Expr>,
    /// From the `~` or name to the end of the type or default.
    pub span: Span,
}

/// A written type (lang-v2 §5.1).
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
    /// `bool`
    Bool,
    /// `string`
    String,
    /// `duration`
    Duration,
    /// `list[T]`
    List(Box<Type>),
    /// `map[T]`
    Map(Box<Type>),
    /// `"a" | "b"`, at least one string.
    Choice(Vec<Choice>),
    /// A named type: a built-in type such as `afkd.Run` or `afkd.Agent`, a plugin's
    /// handle type such as `kanban.Card`, or a user struct, bare (`Repo`) or of another
    /// package (`shared.Repo`). The resolver judges the name.
    Named(QName),
}

/// One string of a choice type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// The string's text.
    pub value: String,
    /// The string's span, quotes included.
    pub span: Span,
}

/// A top-level `for` whose body holds only declarations (lang-v2 §4.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateFor {
    /// `for k, v in xs`.
    pub head: ForHead,
    /// The declarations and nested template `for`s.
    pub items: Vec<Item>,
    /// From `for` to the closing `}`.
    pub span: Span,
}

/// `for binds in iter`: the head a template `for` and a `for` statement share.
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
    /// From the expression's, or the range's `lo`, start to its end.
    pub fn span(&self) -> Span {
        match self {
            ForIter::Expr(expr) => expr.span,
            ForIter::Range { lo, hi } => Span::new(lo.span.start, hi.span.end),
        }
    }
}

/// A settings body, `{ key value … }` (lang-v2 §4.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Body {
    /// The settings, in source order.
    pub settings: Vec<Setting>,
    /// From `{` to `}`.
    pub span: Span,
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
}

/// A setting's value, read without the schema: the checker decides whether the key
/// takes what was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingValue {
    /// An expression: a literal, a name, a bare enum word, a list, a map literal.
    Expr(Expr),
    /// `lo to hi`, a jittered duration.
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
    /// its schema wants one; a code slot written this way lacks its parentheses.
    Block(Block),
    /// A code slot: `on_run(run, card) { … }` (lang-v2 §12.6).
    Slot(Slot),
    /// A nested settings body: `keys { global { quit [ "ctrl-q" ] } }`.
    Body(Body),
}

impl SettingValue {
    /// The value's span.
    pub fn span(&self) -> Span {
        match self {
            SettingValue::Expr(expr) => expr.span,
            SettingValue::Jitter { span, .. } => *span,
            SettingValue::Block(block) => block.span,
            SettingValue::Slot(slot) => slot.span,
            SettingValue::Body(body) => body.span,
        }
    }
}

/// `(params) { statements }` after a code slot's key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    /// The parameters, in order.
    pub params: Vec<SlotParam>,
    /// From `(` to `)`.
    pub params_span: Span,
    /// The statements.
    pub body: Block,
    /// From `(` to the body's `}`.
    pub span: Span,
}

/// A slot parameter: `name` or `name: T`. The trigger kind gives its type; a written
/// one must match it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotParam {
    /// The parameter's name; `_` skips it.
    pub name: Ident,
    /// Its type, if written.
    pub ty: Option<Type>,
    /// From the name to the end of the type.
    pub span: Span,
}

/// `{ statements }` (lang-v2 §7.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// The statements, in order.
    pub stmts: Vec<Stmt>,
    /// From `{` to `}`.
    pub span: Span,
}

/// One statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stmt {
    /// Which statement.
    pub kind: StmtKind,
    /// The statement's span, without its terminator.
    pub span: Span,
}

/// The statements of lang-v2 §7.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StmtKind {
    /// `name := value`.
    Let {
        /// The new local.
        name: Ident,
        /// Its value.
        value: Expr,
    },
    /// `target = value`, `+=`, `-=`, where `target` is a name followed by fields and
    /// indexes.
    Assign {
        /// What is assigned.
        target: Expr,
        /// `=`, `+=` or `-=`.
        op: AssignOp,
        /// The new value.
        value: Expr,
    },
    /// `if … { } else …`.
    If(IfStmt),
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
    /// `return` or `return value`.
    Return(Option<Expr>),
    /// `break`
    Break,
    /// `fail` or `fail "reason"`.
    Fail(Option<StrLit>),
    /// A bare `{ }`.
    Block(Block),
    /// An expression statement: a call or a send, which the checker enforces.
    Expr(Expr),
    /// A `$` line (lang-v2 §7.11).
    Shell(StrLit),
}

/// An assignment operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOp {
    /// `=`
    Set,
    /// `+=`
    Add,
    /// `-=`
    Sub,
}

impl AssignOp {
    /// The operator's spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            AssignOp::Set => "=",
            AssignOp::Add => "+=",
            AssignOp::Sub => "-=",
        }
    }
}

/// `if cond { } [else …]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IfStmt {
    /// The condition.
    pub cond: Expr,
    /// The block run when it holds.
    pub then: Block,
    /// The `else if` or `else` after it.
    pub else_: Option<Else>,
    /// From `if` to the last block's `}`.
    pub span: Span,
}

/// What follows `else`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Else {
    /// `else if …`.
    If(Box<IfStmt>),
    /// `else { }`.
    Block(Block),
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
    /// `parallel for …`: each iteration is a branch.
    For(ForStmt),
}

/// An expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expr {
    /// Which expression.
    pub kind: ExprKind,
    /// The expression's span.
    pub span: Span,
}

/// The expressions of lang-v2 §6.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprKind {
    /// An integer literal.
    Int(i64),
    /// A duration literal.
    Duration {
        /// The number as written.
        value: u64,
        /// Its unit.
        unit: DurationUnit,
    },
    /// A `"…"` or backtick string.
    Str(StrLit),
    /// `true` or `false`.
    Bool(bool),
    /// `self`.
    SelfRef,
    /// A name: a local, constant, definition, namespace or bare enum word.
    Name(String),
    /// `[ a, b ]`.
    List(Vec<Expr>),
    /// `{ key: value }`.
    Map(Vec<MapEntry>),
    /// `Name{ field: value }`, a struct literal (lang-v2 §5.8).
    StructLit {
        /// The struct's name: `Repo`, `shared.Repo`; boxed, so no expression grows.
        name: Box<QName>,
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
    /// `callee(args)`.
    Call {
        /// What is called.
        callee: Box<Expr>,
        /// The arguments, in order.
        args: Vec<Arg>,
    },
    /// `agent <- prompt` (lang-v2 §9.3).
    Send {
        /// The agent.
        agent: Box<Expr>,
        /// The prompt.
        prompt: Box<Expr>,
    },
    /// Stands in for what could not be parsed; the error is already reported.
    Error,
}

/// A unary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// `-`
    Neg,
    /// `!`
    Not,
}

impl UnaryOp {
    /// The operator's spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            UnaryOp::Neg => "-",
            UnaryOp::Not => "!",
        }
    }
}

/// A binary operator (lang-v2 §6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    pub fn as_str(self) -> &'static str {
        match self {
            BinaryOp::Or => "||",
            BinaryOp::And => "&&",
            BinaryOp::Eq => "==",
            BinaryOp::Ne => "!=",
            BinaryOp::Lt => "<",
            BinaryOp::Le => "<=",
            BinaryOp::Gt => ">",
            BinaryOp::Ge => ">=",
            BinaryOp::In => "in",
            BinaryOp::Coalesce => "??",
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
        }
    }

    /// Whether this is one of the comparison level's operators, which never chain.
    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge
                | BinaryOp::In
        )
    }
}

/// What follows the `.` of a field access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Member {
    /// `.name`
    Name(Ident),
    /// `.1`, one of a service's instance copies (lang-v2 §12.5).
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
    /// The value.
    pub value: Expr,
    /// From the name, or the value, to the value's end.
    pub span: Span,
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
}

/// `field: value` in a struct literal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldInit {
    /// The field's name.
    pub name: Ident,
    /// Its value.
    pub value: Expr,
    /// From the name to the value's end.
    pub span: Span,
}

/// A map key: literal, never looked up (lang-v2 §2.6).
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
    /// The text, if nothing in it interpolates.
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
