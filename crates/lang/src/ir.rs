//! A checked program as data (reference §2-§15, §17): what [`fn@build`] returns once
//! [`check`](crate::check()) finds no error, for [`lower()`](crate::lower()) and the
//! engine's evaluator. It owns everything it holds, so it outlives the parsed program.
//! Settings are evaluated, as written, with no defaults filled, and enum words stay words;
//! code is the source's statement tree with every name resolved and nothing evaluated
//! early.

use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize};

use crate::agent::AgentDecl;
use crate::ast::{BinaryOp, DefKind, UnaryOp};
use crate::consts::Value;
use crate::reply::ReplyShape;
use crate::schema::Secrets;
use crate::tool::{ProcTool, Tool};

pub use crate::dollar::Quote;
pub use build::build;

mod build;

/// A checked program's definitions, procs, `daemon` block and plugin config files.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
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
    /// The entry file is a script (§3.7), whose `main` is one of `procs`.
    pub script: bool,
    /// The text of each plugin struct's `secret` field a value known at load holds (§16.3):
    /// a constant's, a setting's or a default's, which every run masks.
    pub secrets: Secrets,
}

/// An installed companion or provider plugin and what its `plugins/@scope/name.afk` sets
/// (§16.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginConfig {
    /// Its install name, `@scope/name`.
    pub install: String,
    /// What its file sets, in source order: empty when it has no file, or no config
    /// schema to read one against.
    pub settings: Settings,
}

/// The `daemon { … }` block (§17.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Daemon {
    /// The file it is written in.
    pub file: PathBuf,
    /// The line of `daemon`.
    pub line: usize,
    /// Its settings.
    pub settings: Settings,
}

/// Where a definition or proc was declared, and what it is called.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queue {
    /// Its name and place.
    pub origin: Origin,
    /// Its settings.
    pub settings: Settings,
}

/// `name :: jail { … }` (§10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sandbox {
    /// Its name and place.
    pub origin: Origin,
    /// Its settings.
    pub settings: Settings,
}

/// `name :: agent(kind) { … }` (§9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    /// Its name and place.
    pub origin: Origin,
    /// Its worker kind.
    pub kind: Kind,
    /// Its settings, afkd's common keys and the kind's together.
    pub settings: Settings,
    /// The shape of its reply, declared in brackets, `claude.agent[T](…)` (§9.3); `None` for
    /// text.
    pub reply: Option<ReplyShape>,
    /// The procs it calls as tools, its `~tools` (§9.8): known at load for an agent declared
    /// with `::`; empty for a local's, whose [`MadeAgent`] gives them as its call runs.
    pub tools: Vec<Tool>,
}

/// An agent a local's call makes when its code runs, `writer := claude.agent(model=m)`
/// (§9.1): what was known at load in its base, and each argument that was not, set over
/// it each time the call runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MadeAgent {
    /// The agent with the arguments known at load, under the local's identity.
    pub base: Agent,
    /// The arguments known only when the call runs, in source order.
    pub args: Vec<MadeArg>,
    /// Its `~tools` (§9.8), evaluated each time the call runs; `None` when it has none.
    pub tools: Option<ToolList>,
}

impl MadeAgent {
    /// The agent the call makes when its arguments' values are `values`, in
    /// [`args`](Self::args) order: each set over the base, a word's text as its word.
    #[must_use]
    pub fn with_values(&self, values: Vec<Value>) -> Agent {
        let mut agent = self.base.clone();
        for (arg, value) in self.args.iter().zip(values) {
            agent.settings.entries.push(arg.setting(value));
        }
        agent
    }
}

/// An argument known only when its call runs: of a [`MadeAgent`], or a setting a call to an
/// agent sets for itself (§9.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MadeArg {
    /// The setting it gives.
    pub key: String,
    /// The line its name is on.
    pub line: usize,
    /// Its value.
    pub value: Expr,
    /// Whether the setting takes a word, as an `effort` does: the value's text is it.
    pub word: bool,
}

impl MadeArg {
    /// The setting it gives when its value is `value`: a word's text as its word.
    #[must_use]
    pub fn setting(&self, value: Value) -> Setting {
        let value = match value {
            Value::Str(word) if self.word => SettingValue::Word(word),
            value => SettingValue::Value(value),
        };
        Setting {
            key: self.key.clone(),
            value,
            line: self.line,
        }
    }
}

/// A `~tools` given in a local's call that makes an agent, or in a call to one (§9.8): its
/// items, and its place among the call's other arguments evaluated as it runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolList {
    /// How many of those arguments stand before it in the source, so that it is evaluated
    /// in its place among them.
    pub at: usize,
    /// Its items.
    pub items: ToolItems,
}

/// What a `~tools` of a call gives: a list written in place, or any other expression of a
/// list of procs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolItems {
    /// A list written in place: each item, in source order.
    Written(Vec<ToolItem>),
    /// A list given as a value: a local, a parameter, a field or a call's result.
    Listed {
        /// The list, evaluated as the call runs.
        list: Box<Expr>,
        /// The type of its items, as a message writes it.
        ty: String,
    },
}

impl ToolItems {
    /// The expressions the items are evaluated from: each written item's proc, or the list.
    pub fn exprs(&self) -> impl Iterator<Item = &Expr> {
        let (written, listed) = match self {
            Self::Written(items) => (items.as_slice(), None),
            Self::Listed { list, .. } => (&[][..], Some(&**list)),
        };
        written.iter().map(|item| &item.proc).chain(listed)
    }

    /// [`exprs`](Self::exprs), to change.
    pub fn exprs_mut(&mut self) -> impl Iterator<Item = &mut Expr> {
        let (written, listed) = match self {
            Self::Written(items) => (items.as_mut_slice(), None),
            Self::Listed { list, .. } => (&mut [][..], Some(&mut **list)),
        };
        written.iter_mut().map(|item| &mut item.proc).chain(listed)
    }
}

/// An item of a `~tools` written in place in a local's call that makes an agent, or in a call
/// to one (§9.8): the proc it calls, evaluated as the call runs, a proc or an `fn.partial`,
/// and its type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolItem {
    /// The proc it calls.
    pub proc: Expr,
    /// Its type, as a message writes it.
    pub ty: String,
}

/// `name :: service(kind) { … }` (§12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proc {
    /// Its name and place.
    pub origin: Origin,
    /// Its parameters and body.
    pub code: Code,
    /// What it is as an agent's tool (§9.8), for each set of parameters an `fn.partial` of it
    /// sets, the empty set for the whole proc: the cards the run finds a proc value's tool by.
    pub tools: Vec<ProcTool>,
}

/// A worker or trigger kind (§9.2, §13, §16.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    /// A compiled-in trigger kind: `interval`.
    Builtin(String),
    /// An agent kind the load declares: `claude`.
    Agent(#[serde(deserialize_with = "crate::interned::agent_decl")] &'static AgentDecl),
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
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Settings {
    /// Each setting.
    pub entries: Vec<Setting>,
}

impl Settings {
    /// The value of the setting `key`, if it was written.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&SettingValue> {
        self.entries
            .iter()
            .find(|setting| setting.key == key)
            .map(|setting| &setting.value)
    }
}

/// `key value`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setting {
    /// The key.
    pub key: String,
    /// Its value.
    pub value: SettingValue,
    /// The key's line.
    pub line: usize,
}

/// A setting's value, shaped by its key's schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SettingValue {
    /// A value known at load. Never an enum word.
    Value(Value),
    /// A bare enum word the key takes (§5.2): `effort High`, `keep_runs On_Fail`.
    Word(String),
    /// A list whose items take enum words, each item a word or a value:
    /// `day 1, First_Mon`.
    List(Vec<Self>),
    /// A jittered duration, `lo~hi` (§2.6).
    Jitter(Value, Value),
    /// A sandbox or queue, by identity.
    Ref(DefRef),
    /// A queue and the place taken on it, `queue heavy(priority=High)` (§9.2): the lane by
    /// identity, then each named argument's value at load, a level as its word.
    Place(DefRef, Vec<(String, Value)>),
    /// A service's `instances` form, its counts folded at load (§12.5): `n(2)`.
    Instances(crate::model::Instances),
    /// A code slot (§12.3).
    Code(Code),
    /// A nested settings body of a plugin config file.
    Tree(Settings),
}

/// A proc's parameters and body, or a code slot's body (§7, §8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Code {
    /// The file the code is written in.
    pub file: PathBuf,
    /// What the code is called: a slot's key, `main` for a script's body, a proc's
    /// identity. [`crate::written_name`] gives the name it was written under.
    pub name: String,
    /// The line of the proc's name, or of the slot's key; of the proc's name for a slot
    /// written as one (§12.6).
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Param {
    /// Its name.
    pub name: String,
    /// Written with `mut`: it is the caller's variable, and the proc's changes to it are
    /// written back to that variable when the proc returns.
    pub mutable: bool,
    /// Written with `~`, so it binds by name only.
    pub named_only: bool,
    /// Its default, a value known at load.
    pub default: Option<Value>,
}

/// `{ statements }`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
            StmtKind::Match { value, arms } => {
                value.strip_lines();
                for arm in arms {
                    if let Some(guard) = &mut arm.guard {
                        guard.strip_lines();
                    }
                    arm.body.strip_lines();
                }
            }
            StmtKind::For(stmt) => stmt.strip_lines(),
            StmtKind::Parallel { max, body } => {
                if let Some(max) = max {
                    max.strip_lines();
                }
                body.strip_lines();
            }
            StmtKind::With { scope, body } => {
                scope.strip_lines();
                body.strip_lines();
            }
            StmtKind::Jailed { body, .. } | StmtKind::Block(body) => body.strip_lines(),
            StmtKind::Let { value, .. }
            | StmtKind::LetMany { value, .. }
            | StmtKind::Discard(value)
            | StmtKind::Expr(value) => value.strip_lines(),
            StmtKind::Assign { target, value, .. } => {
                target.strip_lines();
                value.strip_lines();
            }
            StmtKind::AssignMany { targets, value, .. } => {
                for target in targets.iter_mut().flatten() {
                    target.strip_lines();
                }
                value.strip_lines();
            }
            StmtKind::Return(values) => {
                for value in values {
                    value.strip_lines();
                }
            }
            StmtKind::Fail(reason) => {
                if let Some(reason) = reason {
                    reason.strip_lines();
                }
            }
            StmtKind::Shell(line) => line.strip_lines(),
            StmtKind::Break | StmtKind::Continue => {}
        }
    }
}

fn strip_parts(parts: &mut [Part]) {
    for part in parts {
        if let Part::Interp(value) = part {
            value.strip_lines();
        }
    }
}

/// The statements of §7.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// `target = value`: `target` is a local followed by fields and indexes.
    Assign {
        /// What is assigned.
        target: Expr,
        /// The new value.
        value: Expr,
        /// Whether the place ends in a plugin struct's `secret` field (§16.3), so what it
        /// stores is masked from then on.
        secret: bool,
    },
    /// `a, b = value` (§7.3): each target as for `=`, assigned in order.
    AssignMany {
        /// What is assigned, in order; `None` drops its value.
        targets: Vec<Option<Expr>>,
        /// The multi-value call.
        value: Expr,
        /// Whether each target, in order, ends in a plugin struct's `secret` field (§16.3),
        /// so what it stores is masked from then on.
        secret: Vec<bool>,
    },
    /// `_ = value`: evaluated and dropped on purpose, all its values if it has several,
    /// so §7.9's unused-value warning is not raised.
    Discard(Expr),
    /// `if … { } else …`.
    If(If),
    /// `match value { arms }` (§7.12): the first arm whose pattern takes the value and whose
    /// guard, if it has one, holds runs.
    Match {
        /// The value matched.
        value: Expr,
        /// The arms, in order.
        arms: Vec<MatchArm>,
    },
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
    /// `jailed NAME { }` (§8.2): the block runs inside the declared jail.
    Jailed {
        /// The jail, by identity.
        jail: DefRef,
        /// The statements run inside it.
        body: Block,
    },
    /// `return`, `return value`, or one value per return type.
    Return(Vec<Expr>),
    /// `break`
    Break,
    /// `continue`
    Continue,
    /// `fail(…)` on a line of its own, the prelude call that ends the run (§7.10);
    /// `None` for `fail()`.
    Fail(Option<Expr>),
    /// A bare `{ }`.
    Block(Block),
    /// A call, run for its effect.
    Expr(Expr),
    /// A `$` line (§7.11): each interpolation is quoted for the quote it stands in.
    Shell(ShellLine),
}

/// `if cond { } [else …]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        self.cond.strip_lines();
        self.then.strip_lines();
        match &mut self.else_ {
            Some(Else::If(stmt)) => stmt.strip_lines(),
            Some(Else::Block(block)) => block.strip_lines(),
            None => {}
        }
    }
}

/// What follows `else`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Else {
    /// `else if …`.
    If(Box<If>),
    /// `else { }`.
    Block(Block),
}

/// `pattern => statement`, one arm of a `match`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchArm {
    /// What the arm takes.
    pub pattern: Pattern,
    /// The `if` condition after the pattern, with the names it binds in scope: the arm runs
    /// only when it holds, else the next arm is tried.
    pub guard: Option<Expr>,
    /// What it runs, with the names its pattern binds in scope.
    pub body: Block,
}

/// A match arm's pattern (§7.12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pattern {
    /// `Ok(v)`: a result that worked, its value held by the place: bound to `v`, `Ok(_)`
    /// takes any, `Ok([ ])` only an empty list. A result that gives nothing is `Ok()`, which
    /// holds `Place::Skip`.
    Ok(Place),
    /// `Err(e)`: a result that did not, its error held by the place.
    Err(Place),
    /// `Member` or `Member(a, _, 1)`: an enum value, by its member.
    Member {
        /// The member's name.
        name: String,
        /// Its places, in order, each holding the value the member carries there; empty
        /// for `Member`.
        places: Vec<Place>,
    },
    /// `_`: any value.
    Any,
    /// `e`: any value, bound whole to the name.
    Bind(String),
}

/// One place of a member pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Place {
    /// A name: takes any value and binds it.
    Bind(String),
    /// `_`: takes any value.
    Skip,
    /// A literal: takes only a value equal to it, by `==`.
    Literal(Value),
}

/// `for binds in iter { }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct For {
    /// One or two names, `None` for `_`.
    pub binds: Vec<Option<String>>,
    /// What is iterated.
    pub iter: Iter,
    /// The loop body.
    pub body: Block,
}

impl For {
    fn strip_lines(&mut self) {
        match &mut self.iter {
            Iter::Expr(value) => value.strip_lines(),
            Iter::Range { lo, hi } => {
                lo.strip_lines();
                hi.strip_lines();
            }
        }
        self.body.strip_lines();
    }
}

/// What a `for` iterates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParallelBody {
    /// Each statement is a branch.
    Block(Block),
    /// Each iteration is a branch.
    For(For),
}

impl ParallelBody {
    /// Forgets the lines of the statements it holds.
    fn strip_lines(&mut self) {
        match self {
            Self::Block(block) => block.strip_lines(),
            Self::For(stmt) => stmt.strip_lines(),
        }
    }
}

/// An expression, every name in it resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// The call that makes a local agent, with arguments known only when it runs (§9.1).
    Agent(Box<MadeAgent>),
    /// `env.get(name)`, read when evaluated (§14.6): `nil` when the variable is unset.
    EnvGet(Box<Self>),
    /// The value of a plugin struct's `secret` field in a literal of it (§16.3): evaluated
    /// and given as it is, its text masked in everything the run writes from then on.
    Secret(Box<Self>),
    /// `json.decode[T](text)` (§14.10): the whole text decoded into `T`'s shape, which the
    /// checker took from the type the call names, so no expression stands for a type.
    JsonDecode {
        /// The JSON text.
        text: Box<Self>,
        /// The shape of `T`.
        shape: Box<ReplyShape>,
    },
    /// `json.encode(value, ~indent := false)` (§14.10): the value written as JSON text in
    /// its type's shape, which the checker took from the argument's type.
    JsonEncode {
        /// The value to write.
        value: Box<Self>,
        /// `indent` as passed; `false` when left out.
        indent: Option<Box<Self>>,
        /// The shape of the value's type.
        shape: Box<ReplyShape>,
    },
    /// `Ok(value)` (§5.4): a result that worked.
    Ok(Box<Self>),
    /// `Err(error)` (§5.4): a result that did not.
    Err(Box<Self>),
    /// `Failed("red", 101)` in code: a member of an enum that carries values (§5.2),
    /// built when it is evaluated.
    Member {
        /// The member's name.
        name: String,
        /// The values it carries, in order.
        values: Vec<Self>,
    },
    /// `[ a, b ]`.
    List(Vec<Self>),
    /// `{ key: value }`, in source order.
    Map(Vec<(String, Self)>),
    /// A string with an interpolation not known at load.
    Str(Vec<Part>),
    /// `-x` or `!x`.
    Unary {
        /// The operator.
        op: UnaryOp,
        /// Its operand.
        operand: Box<Self>,
    },
    /// `lhs op rhs`.
    Binary {
        /// The operator.
        op: BinaryOp,
        /// The left side.
        lhs: Box<Self>,
        /// The right side.
        rhs: Box<Self>,
    },
    /// `base.name`, a field of a value.
    Field {
        /// What the field is read from.
        base: Box<Self>,
        /// The field.
        name: String,
    },
    /// `base[index]`.
    Index {
        /// What is indexed.
        base: Box<Self>,
        /// The index.
        index: Box<Self>,
    },
    /// `callee(args)`.
    Call {
        /// What is called.
        callee: Callee,
        /// The arguments, as written; a `math.sum` gets one more, named `zero`, the `0` or
        /// `0.0` an empty list sums to, since a list at run time does not carry its item type
        /// (§14.15).
        args: Vec<Arg>,
    },
    /// An agent or a session called with its prompt, `agent(prompt)` (§9.3).
    Send {
        /// The agent.
        agent: Box<Self>,
        /// The prompt.
        prompt: Box<Self>,
        /// The settings the call sets for itself, `timeout`, `model` or `effort`, in source
        /// order, evaluated each time it runs.
        settings: Vec<MadeArg>,
        /// The tools the call gives the agent in place of its own, `~tools` (§9.8), evaluated
        /// each time it runs; `None` when it gives none.
        tools: Option<ToolList>,
    },
    /// A `$` command as a value (§7.11): each `#{…}` quoted for the quote it stands in, its
    /// outcome an `afkd.Process_Result`.
    Shell(ShellLine),
    /// `fail(…)` reached inside an expression (§7.10): it never gives a value, and ends
    /// the run as the statement does; `None` for `fail()`.
    Fail(Option<Box<Self>>),
    /// `if … else …` where a value stands (§7.4): the value of the branch that runs, the
    /// last statement of each block a [`StmtKind::Expr`] that gives it.
    If(Box<If>),
    /// `match value { arms }` where a value stands (§7.12): the value of the arm that
    /// runs, as an `if` value's blocks give theirs.
    Match {
        /// The value matched.
        value: Box<Self>,
        /// The arms, in order.
        arms: Vec<MatchArm>,
    },
    /// `with scope { }` where a value stands (§7.8): its block's value, given once the
    /// scope is torn down.
    With {
        /// The scope entered.
        scope: Box<Self>,
        /// The statements run inside it.
        body: Block,
    },
    /// `jailed NAME { }` where a value stands (§8.2): its block's value, given once the
    /// jail is left.
    Jailed {
        /// The jail, by identity.
        jail: DefRef,
        /// The statements run inside it.
        body: Block,
    },
    /// `parallel { }` or `parallel for …` where a value stands (§4.11): one value per
    /// branch, the last statement of each a [`StmtKind::Expr`] that gives it, or a list of
    /// the body's, for a `for`. One branch's value is that value alone, any other count a
    /// multi-value.
    Parallel {
        /// `N` in `(max=N)`.
        max: Option<Box<Self>>,
        /// The branches. Boxed, as a `for` holds an expression.
        body: Box<ParallelBody>,
    },
    /// A proc written inline (§6.4), made when it is evaluated: the hidden proc `proc`, by
    /// identity, `<holder>::proc@<line>`, which takes each of `copies` as a trailing named-only
    /// parameter. The value is that proc itself when nothing is copied, else the proc bound to
    /// the values the locals `copies` name have at that moment, so a later change to a local
    /// is not seen.
    Inline {
        /// The hidden proc's identity.
        proc: String,
        /// The locals and parameters of the code around it that it reads, in the order it
        /// first reads each.
        copies: Vec<String>,
    },
}

impl Expr {
    /// Forgets the lines of the statements it holds, in the blocks of an `if`, `match`
    /// or `with` value anywhere inside it.
    fn strip_lines(&mut self) {
        match self {
            Self::If(stmt) => stmt.strip_lines(),
            Self::Match { value, arms } => {
                value.strip_lines();
                for arm in arms {
                    if let Some(guard) = &mut arm.guard {
                        guard.strip_lines();
                    }
                    arm.body.strip_lines();
                }
            }
            Self::With { scope, body } => {
                scope.strip_lines();
                body.strip_lines();
            }
            Self::Jailed { body, .. } => body.strip_lines(),
            Self::Parallel { max, body } => {
                if let Some(max) = max {
                    max.strip_lines();
                }
                body.strip_lines();
            }
            Self::Agent(made) => {
                for arg in &mut made.args {
                    arg.value.strip_lines();
                }
                for item in made
                    .tools
                    .iter_mut()
                    .flat_map(|tools| tools.items.exprs_mut())
                {
                    item.strip_lines();
                }
            }
            Self::EnvGet(inner) | Self::Ok(inner) | Self::Err(inner) => inner.strip_lines(),
            Self::JsonDecode { text, .. } => text.strip_lines(),
            Self::JsonEncode { value, indent, .. } => {
                value.strip_lines();
                if let Some(indent) = indent {
                    indent.strip_lines();
                }
            }
            Self::Binary { lhs, rhs, .. }
            | Self::Index {
                base: lhs,
                index: rhs,
            } => {
                lhs.strip_lines();
                rhs.strip_lines();
            }
            Self::List(items) | Self::Member { values: items, .. } => {
                for item in items {
                    item.strip_lines();
                }
            }
            Self::Map(entries) => {
                for (_, value) in entries {
                    value.strip_lines();
                }
            }
            Self::Str(parts) => strip_parts(parts),
            Self::Shell(line) => line.strip_lines(),
            Self::Unary { operand: inner, .. }
            | Self::Field { base: inner, .. }
            | Self::Secret(inner) => {
                inner.strip_lines();
            }
            Self::Call { callee, args } => {
                if let Callee::Slot {
                    instance: inner, ..
                }
                | Callee::Value(inner) = callee
                {
                    inner.strip_lines();
                }
                for arg in args {
                    arg.value.strip_lines();
                }
            }
            Self::Send {
                agent,
                prompt,
                settings,
                tools,
            } => {
                agent.strip_lines();
                prompt.strip_lines();
                for setting in settings {
                    setting.value.strip_lines();
                }
                for item in tools.iter_mut().flat_map(|tools| tools.items.exprs_mut()) {
                    item.strip_lines();
                }
            }
            Self::Fail(reason) => {
                if let Some(reason) = reason {
                    reason.strip_lines();
                }
            }
            // The hidden proc it names is a proc of the program, stripped with them.
            Self::Value(_)
            | Self::Local(_)
            | Self::SelfRef
            | Self::Def(_)
            | Self::Inline { .. } => {}
        }
    }
}

/// A piece of a string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Part {
    /// Literal text.
    Text(String),
    /// A `#{…}`.
    Interp(Expr),
}

/// A piece of a `$` command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShellPart {
    /// Shell text, as written.
    Text(String),
    /// A `#{…}`, its value quoted for the quote it stands in.
    Interp {
        /// The value.
        value: Expr,
        /// The quote it stands in on the line.
        quote: Quote,
    },
}

/// A `$` line (§7.11), run as a statement or as a value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellLine {
    /// The options of its `$(…)`, each named for the `sh` parameter it sets, evaluated left to
    /// right before the command; empty for a line without them.
    pub opts: Vec<Arg>,
    /// The command: its text, and each `#{…}` to quote for the quote it stands in.
    pub parts: Vec<ShellPart>,
}

impl ShellLine {
    /// A line without options.
    #[must_use]
    pub fn new(parts: Vec<ShellPart>) -> Self {
        Self {
            opts: Vec::new(),
            parts,
        }
    }

    fn strip_lines(&mut self) {
        for opt in &mut self.opts {
            opt.value.strip_lines();
        }
        for part in &mut self.parts {
            if let ShellPart::Interp { value, .. } = part {
                value.strip_lines();
            }
        }
    }
}

/// One call argument.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Arg {
    /// The name of a named argument.
    pub name: Option<String>,
    /// Written with `mut`: the value is a place, which the callee's `mut` parameter is
    /// for the call, and is set from it when the call returns.
    pub mutable: bool,
    /// The value.
    pub value: Expr,
}

/// What a call calls.
///
/// It derives only `Serialize`: its `Deserialize` is written by hand below. A derived one
/// cannot work, since `serde_derive` implicitly borrows the `&'static str` fields of
/// [`Std`](Self::Std) and would emit `impl Deserialize<'static>`, which no deserializer of a
/// shorter lifetime satisfies. The hand-written one reads the text into a `String` and gives
/// it back through [`crate::interned::str`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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

/// [`Callee`] as serde reads it: the same variants and field names, with `Std`'s text owned.
#[derive(Deserialize)]
#[serde(rename = "Callee")]
enum CalleeMirror {
    Proc(String),
    Std { ns: Option<String>, name: String },
    Plugin { install: String, action: String },
    Slot { instance: Box<Expr>, slot: String },
    Value(Box<Expr>),
}

impl<'de> Deserialize<'de> for Callee {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match CalleeMirror::deserialize(deserializer)? {
            CalleeMirror::Proc(identity) => Self::Proc(identity),
            CalleeMirror::Std { ns, name } => Self::Std {
                ns: ns.as_deref().map(crate::interned::str),
                name: crate::interned::str(&name),
            },
            CalleeMirror::Plugin { install, action } => Self::Plugin { install, action },
            CalleeMirror::Slot { instance, slot } => Self::Slot { instance, slot },
            CalleeMirror::Value(value) => Self::Value(value),
        })
    }
}

/// A definition, by kind and identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefRef {
    /// Which kind of definition.
    pub kind: DefKind,
    /// Its qualified identity.
    pub identity: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read<T: Serialize + serde::de::DeserializeOwned>(value: &T) -> T {
        serde_json::from_str(&serde_json::to_string(value).unwrap()).unwrap()
    }

    fn call(callee: Callee, args: Vec<Arg>) -> Expr {
        Expr::Call { callee, args }
    }

    fn arg(value: Expr) -> Arg {
        Arg {
            name: None,
            mutable: false,
            value,
        }
    }

    #[test]
    fn a_std_callee_reads_back_with_and_without_a_namespace() {
        let sh = Callee::Std {
            ns: None,
            name: "sh",
        };
        let push = Callee::Std {
            ns: Some("list"),
            name: "push",
        };
        assert_eq!(read(&sh), sh);
        assert_eq!(read(&push), push);
        let Callee::Std { name, .. } = read(&sh) else {
            panic!("a std callee");
        };
        assert!(std::ptr::eq(name, crate::interned::str("sh")));
    }

    #[test]
    fn code_with_a_jailed_block_a_call_of_each_callee_and_a_shell_line_reads_back() {
        let local = || Expr::Local("x".to_owned());
        let jail = DefRef {
            kind: DefKind::Sandbox,
            identity: "strict".to_owned(),
        };
        let calls = vec![
            call(Callee::Proc("deploy.ship".to_owned()), vec![arg(local())]),
            call(
                Callee::Std {
                    ns: Some("list"),
                    name: "push",
                },
                vec![arg(local()), arg(Expr::Value(Value::Int(1)))],
            ),
            call(
                Callee::Std {
                    ns: None,
                    name: "sh",
                },
                vec![],
            ),
            call(
                Callee::Plugin {
                    install: "@afkd/kanban".to_owned(),
                    action: "move_to".to_owned(),
                },
                vec![],
            ),
            call(
                Callee::Slot {
                    instance: Box::new(local()),
                    slot: "on_done".to_owned(),
                },
                vec![],
            ),
            call(Callee::Value(Box::new(local())), vec![]),
        ];
        let mut stmts: Vec<Stmt> = calls
            .into_iter()
            .map(|expr| Stmt {
                kind: StmtKind::Expr(expr),
                line: 4,
            })
            .collect();
        stmts.push(Stmt {
            kind: StmtKind::Shell(ShellLine::new(vec![
                ShellPart::Text("echo ".to_owned()),
                ShellPart::Interp {
                    value: local(),
                    quote: Quote::Bare,
                },
            ])),
            line: 5,
        });
        let code = Code {
            file: PathBuf::from("main.afk"),
            name: "go".to_owned(),
            line: 1,
            params: vec![Param {
                name: "x".to_owned(),
                mutable: true,
                named_only: false,
                default: Some(Value::Str("日本\n".to_owned())),
            }],
            slot_params: vec![None, Some("run".to_owned())],
            passed_run: false,
            body: Block {
                stmts: vec![Stmt {
                    kind: StmtKind::Jailed {
                        jail,
                        body: Block { stmts },
                    },
                    line: 2,
                }],
            },
        };
        assert_eq!(read(&code), code);
    }
}
