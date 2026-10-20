//! A checked program as data (lang-v2 §4-§17, §19): what [`build`] returns once
//! [`check`](crate::check()) finds no error, for [`lower()`](crate::lower()) to lower onto
//! the runtime model and for the engine's v2 evaluator to run.
//!
//! The IR owns everything it holds, so it outlives the parsed [`Program`] it came from.
//! Its declarative half is evaluated: every setting is the value it has at load. Its code
//! half, the proc bodies and code slots, is the statement tree of the source with every
//! name resolved: a local (a slot's parameters included), a value known at load, a
//! definition by identity, a proc, a std function or a plugin's member. Nothing in code
//! is evaluated early.
//!
//! Decisions the spec leaves to the IR:
//! - **Settings are what was written**, in source order: a key left out is absent, not
//!   filled with its default, so the consumer of each body owns its defaults, as it does
//!   for v1's settings trees.
//! - **Enum words stay words in settings.** A bare word a key's schema takes is a
//!   [`SettingValue::Word`], never a string: `network none` is the word, not the text
//!   `"none"`. The daemon's `password nil` is [`SettingValue::Value`] of [`Value::Nil`],
//!   the one setting `nil` is a value of (§17.1). In code an enum value, `.top` or `Target.staging`, is its
//!   member's name as a string (§5.2): the checker keeps enums and strings apart.
//! - **Parentheses are gone**, and lines are 1-based, from the start of what they mark.
//! - **`_ = v` is [`StmtKind::Discard`]**, and a destructuring's `_` is `None`: `_` is
//!   never a local.
//! - **A sandbox's listed scratch dir is dropped**: `run.scratch_dir` in `read_write` or
//!   `read_only`, which every sandbox binds anyway (§10.1).
//!
//! [`Program`]: crate::Program

use std::path::PathBuf;

use crate::ast::{AssignOp, BinaryOp, DefKind, UnaryOp};
use crate::consts::Value;

mod build;

pub use build::build;

/// A checked program's definitions, procs, `daemon` block and plugin config files.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Program {
    /// Every queue, in package, file and source order.
    pub queues: Vec<Queue>,
    /// Every sandbox, in the same order.
    pub sandboxes: Vec<Sandbox>,
    /// Every agent, in the same order.
    pub agents: Vec<Agent>,
    /// Every service, in the same order.
    pub services: Vec<Service>,
    /// Every proc, in the same order.
    pub procs: Vec<Proc>,
    /// The `daemon` block, if `package main` has one.
    pub daemon: Option<Daemon>,
    /// Every installed companion, by install name (§16.1).
    pub companions: Vec<PluginConfig>,
    /// Every installed provider whose manifest declares a config schema, by install name
    /// (§16.4).
    pub provider_configs: Vec<PluginConfig>,
}

/// An installed companion or provider plugin and what its `plugins/@scope/name.afkd` sets
/// (§16.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConfig {
    /// Its install name, `@scope/name`.
    pub install: String,
    /// What its file sets, in source order: empty when it has no file, or no config
    /// schema to read one against.
    pub settings: Settings,
}

/// The `daemon { … }` block (§17.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Daemon {
    /// The file it is written in.
    pub file: PathBuf,
    /// The line of `daemon`.
    pub line: usize,
    /// Its settings.
    pub settings: Settings,
}

/// Where a definition or proc was declared, and what it is called.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    /// Its qualified identity (§3.6): `roadmap`, `afkd.develop`.
    pub identity: String,
    /// Its package.
    pub package: String,
    /// The file it is declared in.
    pub file: PathBuf,
    /// The line of its name.
    pub line: usize,
}

/// `name :: queue { … }` (§11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queue {
    /// Its name and place.
    pub origin: Origin,
    /// Its settings.
    pub settings: Settings,
}

/// `name :: sandbox { … }` (§10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sandbox {
    /// Its name and place.
    pub origin: Origin,
    /// Its settings.
    pub settings: Settings,
}

/// `name :: agent(kind) { … }` (§9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    /// Its name and place.
    pub origin: Origin,
    /// Its worker kind.
    pub kind: Kind,
    /// Its settings, afkd's common keys and the kind's together.
    pub settings: Settings,
}

/// `name :: service(kind) { … }` (§12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// Its name and place.
    pub origin: Origin,
    /// Its trigger kind.
    pub kind: Kind,
    /// Its settings: the reserved keys of §12.1, its trigger's, and its code slots as
    /// [`SettingValue::Code`].
    pub settings: Settings,
}

/// `name :: proc(…) { … }` (§8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    /// Its name and place.
    pub origin: Origin,
    /// Its parameters and body.
    pub code: Code,
}

/// A worker or trigger kind (§9.2, §13, §16.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// A compiled-in kind: `claude`, `interval`.
    Builtin(String),
    /// A kind a provider plugin's manifest declares.
    Plugin {
        /// The plugin's install name, `@scope/name`.
        install: String,
        /// The kind's name in the manifest: `card` for `service(kanban)` when `card` is
        /// the plugin's main trigger kind.
        kind: String,
    },
}

/// A settings body: what was written, in source order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Settings {
    /// Each setting.
    pub entries: Vec<Setting>,
}

impl Settings {
    /// The value of the setting `key`, if it was written.
    pub fn get(&self, key: &str) -> Option<&SettingValue> {
        self.entries
            .iter()
            .find(|setting| setting.key == key)
            .map(|setting| &setting.value)
    }
}

/// `key value`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting {
    /// The key.
    pub key: String,
    /// Its value.
    pub value: SettingValue,
    /// The key's line.
    pub line: usize,
}

/// A setting's value, shaped by its key's schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingValue {
    /// A value known at load. Never an enum word.
    Value(Value),
    /// A bare enum word the key takes (§5.2): `effort high`, `network none`.
    Word(String),
    /// A list whose items take enum words, each item a word or a value:
    /// `day 1, first_mon`.
    List(Vec<SettingValue>),
    /// A jittered duration, `lo~hi` (§2.6).
    Jitter(Value, Value),
    /// A sandbox or queue, by identity.
    Ref(DefRef),
    /// A code slot (§12.3).
    Code(Code),
    /// Nested settings bodies (`top.afkd`'s `keys`).
    Tree(Settings),
}

/// A proc's parameters and body, or a code slot's body (§7, §8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Code {
    /// The file the code is written in.
    pub file: PathBuf,
    /// The line of the proc's name, or of the slot's key.
    pub line: usize,
    /// A proc's parameters, in order; a code slot has none.
    pub params: Vec<Param>,
    /// A code slot's named parameters, in the order its kind passes them, `None` for
    /// `_` (§12.6); a proc has none.
    pub slot_params: Vec<Option<String>>,
    /// Whether its kind passes it the run first: true for `on_run` and the hooks run
    /// after the run; false for the base slots, a hook run before the run, which no run
    /// exists for yet, and a proc (§12.6).
    pub passed_run: bool,
    /// The statements.
    pub body: Block,
}

impl Code {
    /// Forgets where the code was written: every line zeroed and the file emptied, so
    /// two bodies compare equal when only comments, blank lines or layout differ.
    pub fn strip_lines(&mut self) {
        self.file = PathBuf::new();
        self.line = 0;
        self.body.strip_lines();
    }
}

/// A proc parameter (§8.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    /// Its name.
    pub name: String,
    /// Written with `~`, so it binds by name only.
    pub named_only: bool,
    /// Its default, a value known at load.
    pub default: Option<Value>,
}

/// `{ statements }`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Block {
    /// The statements, in order.
    pub stmts: Vec<Stmt>,
}

impl Block {
    fn strip_lines(&mut self) {
        for stmt in &mut self.stmts {
            stmt.strip_lines();
        }
    }
}

/// One statement and its line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stmt {
    /// Which statement.
    pub kind: StmtKind,
    /// The line it starts on.
    pub line: usize,
}

impl Stmt {
    fn strip_lines(&mut self) {
        self.line = 0;
        match &mut self.kind {
            StmtKind::If(stmt) => stmt.strip_lines(),
            StmtKind::For(stmt) => stmt.body.strip_lines(),
            StmtKind::Parallel { body, .. } => match body {
                ParallelBody::Block(block) => block.strip_lines(),
                ParallelBody::For(stmt) => stmt.body.strip_lines(),
            },
            StmtKind::With { body, .. } | StmtKind::Block(body) => body.strip_lines(),
            StmtKind::Let { .. }
            | StmtKind::LetMany { .. }
            | StmtKind::Assign { .. }
            | StmtKind::AssignMany { .. }
            | StmtKind::Discard(_)
            | StmtKind::Return(_)
            | StmtKind::Break
            | StmtKind::Fail(_)
            | StmtKind::Expr(_)
            | StmtKind::Shell(_) => {}
        }
    }
}

/// The statements of §7.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StmtKind {
    /// `name := value`.
    Let {
        /// The new local.
        name: String,
        /// Its value.
        value: Expr,
    },
    /// `a, b := value` (§7.2): one new local per value of a multi-value call.
    LetMany {
        /// The new locals, in order; `None` drops its value.
        names: Vec<Option<String>>,
        /// The multi-value call.
        value: Expr,
    },
    /// `target = value`, `+=`, `-=`: `target` is a local followed by fields and indexes.
    Assign {
        /// What is assigned.
        target: Expr,
        /// The operator.
        op: AssignOp,
        /// The new value.
        value: Expr,
    },
    /// `a, b = value` (§7.3): each target as for `=`, assigned in order.
    AssignMany {
        /// What is assigned, in order; `None` drops its value.
        targets: Vec<Option<Expr>>,
        /// The multi-value call.
        value: Expr,
    },
    /// `_ = value`: evaluated and dropped on purpose, all its values if it has several,
    /// so §7.9's unused-value warning is not raised.
    Discard(Expr),
    /// `if … { } else …`.
    If(If),
    /// `for binds in iter { }`.
    For(For),
    /// `parallel { }` or `parallel for …`.
    Parallel {
        /// `N` in `(max=N)`.
        max: Option<Expr>,
        /// The branches.
        body: ParallelBody,
    },
    /// `with scope { }`.
    With {
        /// The scope entered.
        scope: Expr,
        /// The statements run inside it.
        body: Block,
    },
    /// `return`, `return value`, or one value per return type.
    Return(Vec<Expr>),
    /// `break`
    Break,
    /// `fail(…)` on a line of its own, the prelude call that ends the run (§7.10);
    /// `None` for `fail()`.
    Fail(Option<Expr>),
    /// A bare `{ }`.
    Block(Block),
    /// A call or a send, run for its effect.
    Expr(Expr),
    /// A `$` line (§7.11): its interpolations are quoted as one shell word each.
    Shell(Vec<Part>),
}

/// `if cond { } [else …]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct If {
    /// The condition.
    pub cond: Expr,
    /// The block run when it holds.
    pub then: Block,
    /// What follows `else`.
    pub else_: Option<Else>,
}

impl If {
    fn strip_lines(&mut self) {
        self.then.strip_lines();
        match &mut self.else_ {
            Some(Else::If(stmt)) => stmt.strip_lines(),
            Some(Else::Block(block)) => block.strip_lines(),
            None => {}
        }
    }
}

/// What follows `else`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Else {
    /// `else if …`.
    If(Box<If>),
    /// `else { }`.
    Block(Block),
}

/// `for binds in iter { }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct For {
    /// One or two names, `None` for `_`.
    pub binds: Vec<Option<String>>,
    /// What is iterated.
    pub iter: Iter,
    /// The loop body.
    pub body: Block,
}

/// What a `for` iterates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Iter {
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

/// The branches of a `parallel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParallelBody {
    /// Each statement is a branch.
    Block(Block),
    /// Each iteration is a branch.
    For(For),
}

/// An expression, every name in it resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    /// A value known at load: a literal, a constant, a proc by identity (§8.1), or an
    /// `env.get(…)` read at load.
    /// [`Value::Nil`] is `nil`, written, or an unset variable read at load (§5.7).
    Value(Value),
    /// A local, parameter or loop variable.
    Local(String),
    /// `self`, the running service (§8.4).
    SelfRef,
    /// A definition, by identity: a service's instance copy `develop.1` included.
    Def(DefRef),
    /// `env.get(name)`, read when evaluated (§14.6): `nil` when the variable is unset.
    EnvGet(Box<Expr>),
    /// `[ a, b ]`.
    List(Vec<Expr>),
    /// `{ key: value }`, in source order.
    Map(Vec<(String, Expr)>),
    /// A string with an interpolation not known at load.
    Str(Vec<Part>),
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
        /// The left side.
        lhs: Box<Expr>,
        /// The right side.
        rhs: Box<Expr>,
    },
    /// `base.name`, a field of a value.
    Field {
        /// What the field is read from.
        base: Box<Expr>,
        /// The field.
        name: String,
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
        callee: Callee,
        /// The arguments, as written.
        args: Vec<Arg>,
    },
    /// `agent <- prompt` (§9.3).
    Send {
        /// The agent.
        agent: Box<Expr>,
        /// The prompt.
        prompt: Box<Expr>,
    },
    /// A `$` command as a value (§7.11): each `#{…}` quoted as one shell word, its
    /// outcome a `core.Process_Result`.
    Shell(Vec<Part>),
    /// `fail(…)` reached inside an expression (§7.10): it never gives a value, and ends
    /// the run as the statement does; `None` for `fail()`.
    Fail(Option<Box<Expr>>),
}

/// A piece of a string or a `$` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    /// Literal text.
    Text(String),
    /// A `#{…}`.
    Interp(Expr),
}

/// One call argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arg {
    /// The name of a named argument.
    pub name: Option<String>,
    /// The value.
    pub value: Expr,
}

/// What a call calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Callee {
    /// A proc, by identity.
    Proc(String),
    /// A prelude function (`ns` is `None`) or a std namespace's (§14).
    Std {
        /// The namespace.
        ns: Option<&'static str>,
        /// The function.
        name: &'static str,
    },
    /// A plugin's action (§16.3): `kanban.move_to`.
    Plugin {
        /// The plugin's install name.
        install: String,
        /// The action, its segments joined by `.`.
        action: String,
    },
    /// A schema slot (§5.11), called through the instance `instance` evaluates to: the
    /// proc its slot `slot` is, or nothing when the instance leaves it out.
    Slot {
        /// The instance.
        instance: Box<Expr>,
        /// The slot's name.
        slot: String,
    },
    /// A value of a proc type (§8.1), called through the proc it holds; or one the
    /// checker could not type, called when the run reaches it.
    Value(Box<Expr>),
}

/// A definition, by kind and identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefRef {
    /// Which kind of definition.
    pub kind: DefKind,
    /// Its qualified identity.
    pub identity: String,
}
