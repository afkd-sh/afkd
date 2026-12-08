//! Calls at load (reference §5.2): what a constant's value calls, run as the constant is evaluated,
//! and what a setting or a parameter's default calls (§5.3, §6.2), run as it is walked, before the
//! checker and the IR exist. A std function that runs at load (§14), such as `len` or `str.lower`,
//! gives the value the engine's evaluator would, through its twin in [`super::library`], and so do
//! `fail` and `fn.partial`. `math.sum` of an empty list gives the zero of the item type its list is
//! written with, as the IR hands a run's call. A top-level proc runs over its syntax tree once a
//! static scan of its body, and of every proc it calls, finds that it only computes. It may fail,
//! and it is bounded by the load's steps, by how deep it nests, and by a value's bounds. What the
//! checker or the resolver reports stops it without a message, so nothing is reported twice.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::ast::{
    self, Arg, AssignOp, BinaryOp, Block, DeclValue, Else, Expr, ExprKind, FieldInit, ForIter,
    ForStmt, IfStmt, MatchStmt, Member, Pattern, PatternKind, PatternPlace, PlaceKind, QName, Stmt,
    StmtKind, StrPart, TypeKind,
};
use crate::check::strip_parens;
use crate::diag::{Diagnostic, Span};
use crate::float::Float;
use crate::package::{FileId, Tests};
use crate::parser::{self, MAX_DEPTH};
use crate::resolve::{
    flatten, identity, member_key, member_span, Resolver, Snapshot, Target, TestRan, TestStop,
};
use crate::stdlib::{self, StdFn};

use super::{
    apply_binary, apply_unary, call_at_load, enum_member, fail_outside_a_fallback,
    json_encode_at_load, measure, nests_deeper, std_enum_member, value_too_deep, value_too_large,
    Bound, Calls, Charge, Cx, Entries, Given, LoadHost, Node, OpFault, ProcRef, Size, State, Value,
    ALIAS_DEPTH,
};

pub(crate) use fakes::Fakes;
mod fakes;
mod higher;
mod inspect;

/// The most steps the procs a load calls run in all (§5.2).
const MAX_LOAD_STEPS: usize = 1_000_000;

/// The bytes of text one step pays for, where a value read, bound, assigned, passed or
/// returned costs a step for each value it holds and for each this many bytes of its text.
const TEXT_PER_STEP: usize = 64;

/// Where a call at load outside a constant is made (§5.3, §6.2).
#[derive(Clone, Copy)]
pub(crate) enum LoadSite<'p> {
    /// A setting's value, of the definition it is a setting of, which a proc it calls cannot
    /// read back; `None` for the `daemon` block's.
    Setting(Option<&'p ast::Decl>),
    /// A parameter's default.
    Default,
}

/// A top-level proc, as a call at load runs it.
#[derive(Clone, Copy)]
pub(super) struct ProcAt<'p> {
    pkg: &'p str,
    /// The file it is declared in.
    file: FileId,
    decl: &'p ast::Decl,
    proc: &'p ast::Proc,
}

impl ProcAt<'_> {
    /// Its key: its file, and where its name starts.
    fn key(&self) -> (FileId, usize) {
        (self.file, self.decl.name.span.start)
    }
}

/// What a call's callee is, as a proc running at load takes it.
enum Callee<'p> {
    /// A member it builds, by name: `Ok(…)`, `Failed(…)`, `Status.Failed(…)` (§5.2).
    Member(String),
    /// `fail` or `fn.partial`, which take arguments of their own.
    Builtin(&'static str),
    /// A std function that runs at load (§14), other than those two: `len`, `str.lower`.
    Std(StdFn),
    /// A std function that does not run at load, as the call writes it, `time.now`, `sh`, and
    /// whether it draws a random value, `rnd.int`, which is only known at run time.
    NotAtLoad(String, bool),
    /// A `test.*` call, which only a test's body makes (§14.28): it sets a fake, and runs
    /// nothing at load.
    Fake(StdFn),
    /// A call a test's fakes answer, the prelude's `sh` or `exec` (§19.6): it does not run at
    /// load, as [`NotAtLoad`](Self::NotAtLoad) says, and a faked test may reach it. A `$` line
    /// is one too, which is no call.
    Effect(&'static str),
    /// A call a test's HTTP fakes answer, `net.http_get`, `net.http_post` or
    /// `net.http_request`, with the callee as the call writes it (§19.6): it does not run at
    /// load, as [`Effect`](Self::Effect) says, and a faked test may reach it.
    Http(StdFn, String),
    /// A call a test's file system answers, an `fs` call but the withables, or `path.abs` or
    /// `path.home`, with the callee as the call writes it (§19.6): it does not run at load, as
    /// [`Http`](Self::Http) says, and a faked test may reach it.
    Fs(StdFn, String),
    /// A top-level proc.
    Proc(ProcAt<'p>),
    /// What does not only compute, as the load error names it: `sh`, `fs.read_file`,
    /// `agent "builder"`, `the proc value hook`.
    Reaches(String),
    /// What the checker or the resolver reports.
    Open,
}

/// One thing a proc's body does that does not only compute, where it is found.
#[derive(Debug)]
struct Found {
    /// What it is, as the load error names it.
    what: String,
    /// The name of the local definition it is, which the hint says to move.
    local: Option<String>,
    /// The top-level definition it is a read of, by its file and where its name starts.
    def: Option<(FileId, usize)>,
    /// Whether a faked test's fakes answer it: a call of `sh` or `exec`, or a `$` line, or a
    /// call of `net.http_get`, `net.http_post` or `net.http_request`, or a call of an `fs`
    /// function but the withables, or of `path.abs` or `path.home`.
    fakeable: bool,
    file: FileId,
    span: Span,
}

/// Which of what a proc reaches counts (§19.3): everything that does not only compute, or,
/// for a faked test, what its fakes do not answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReachMode {
    /// Every thing found.
    All,
    /// Every thing found but a [`fakeable`](Found::fakeable) one: a call of `sh`, `exec`, a
    /// net call, an `fs` call but a withable, `path.abs` or `path.home`, or a `$` line.
    Unfaked,
}

/// What a proc running at load reaches that does not only compute (§5.2): the first such
/// thing in source order in the proc, or in a proc it calls.
#[derive(Debug)]
pub(super) struct Reach {
    /// The proc whose reach this is, by identity.
    proc: String,
    found: Rc<Found>,
    /// The proc it calls that reaches it, by its key in the memo; `None` when it holds it
    /// itself. A chain is followed key by key, so no reach copies the procs past it.
    through: Option<(FileId, usize)>,
}

/// What the scan of one top-level proc found (§5.2).
pub(super) struct Scanned<'p> {
    /// What it reaches that does not only compute, if anything.
    reach: Option<Reach>,
    /// The top-level constants and struct constants it reads, in source order.
    reads: Vec<Node<'p>>,
    /// The top-level procs it calls, in source order.
    calls: Vec<ProcAt<'p>>,
}

/// What a proc reaches at load, and the proc it calls that reaches it, `None` when it holds
/// it itself, as [`Reach`] keeps them.
type Reached = (Rc<Found>, Option<(FileId, usize)>);

/// A proc a reach walks, with what its scan found, while its component is worked out.
struct Visit<'p> {
    proc: ProcAt<'p>,
    events: Vec<Event<'p>>,
    reads: Vec<Node<'p>>,
    /// The next of its events to walk.
    next: usize,
    /// The order the walk entered it in, and the lowest such order it reaches back to.
    order: usize,
    low: usize,
}

/// What a scan of one proc found, in source order.
enum Event<'p> {
    /// A thing that does not only compute.
    Found(Rc<Found>),
    /// A call of a top-level proc, at the span of the call, whose own reach is this proc's.
    Calls(ProcAt<'p>, Span),
}

/// Why a proc running at load stopped before it gave its values.
enum Stop {
    /// `return`, with its values.
    Return(Vec<Value>),
    /// `break`.
    Break,
    /// `continue`.
    Continue,
    /// A `fail(…)`, or a fault such as a division by zero, with its message.
    Fail(String),
    /// The load ran past [`MAX_LOAD_STEPS`].
    Steps,
    /// A value it built is past a bound on one value.
    TooLarge(super::Over),
    /// A value it built nests deeper than [`MAX_DEPTH`].
    TooDeep,
    /// Its calls, statements and expressions nest deeper than [`MAX_DEPTH`].
    Nested,
    /// `math.sum` of an empty list whose item type no written type gives.
    NoItemType,
    /// A `json.decode` that reads a type parameter of the proc it is in, whose type a call at
    /// load does not know (§8.7).
    TypeParameter {
        /// The callee as the proc writes it: `json.decode`.
        decode: String,
        /// The type parameter the decode's type names.
        param: String,
        /// The proc, by identity.
        proc: String,
    },
    /// What the checker or the resolver reports: the proc gives no value, silently.
    Stuck,
}

impl Stop {
    /// Whether it fails a test: any stop that has a [`reason`](Self::reason).
    fn fails(&self) -> bool {
        !matches!(
            self,
            Self::Return(_) | Self::Break | Self::Continue | Self::Stuck
        )
    }

    /// Why a test that this stopped failed, in the words the load's diagnostics use; `None`
    /// for a stop that is no failure, or that the checker or the resolver reports.
    fn reason(&self) -> Option<String> {
        let at = Span::default();
        Some(match self {
            Self::Fail(reason) => reason.clone(),
            Self::Steps => steps_reason(),
            Self::Nested => nesting_reason(),
            Self::TooLarge(over) => value_too_large(at, *over, Bound::Value).message,
            Self::TooDeep => value_too_deep(at).message,
            Self::NoItemType => NO_ITEM_TYPE.to_owned(),
            Self::TypeParameter {
                decode,
                param,
                proc,
            } => type_parameter_reason(decode, param, proc),
            Self::Return(_) | Self::Break | Self::Continue | Self::Stuck => return None,
        })
    }
}

/// What running a part of a proc gives, or why it stopped.
type Flow<T> = Result<T, Stop>;

/// A proc running at load: its file, and its locals, a scope per block, innermost last.
struct Frame<'p> {
    file: FileId,
    scopes: Vec<HashMap<&'p str, Local>>,
    /// It evaluates a parameter's default, where nothing is called but procs and the std
    /// functions that run at load, `fn.partial` among them (§6.2).
    default: bool,
    /// The top-level proc it runs, whose type parameters a `json.decode` may not read at load;
    /// `None` for a test's body.
    decl: Option<&'p ast::Decl>,
    /// The declared type of the local each call that takes a type it is not given in brackets
    /// goes to, by the callee's span (§14.10): what such a call reads its text as.
    reads_into: HashMap<Span, &'p ast::Type>,
}

/// A local's value, and its size, measured when it was bound or last assigned.
struct Local {
    value: Value,
    size: Size,
    /// The zero `math.sum` gives an empty list it holds, by the item type of the type it is
    /// written with: `0` for a `list[int]`, `0.0` for a `list[float]`. `None` where no type
    /// is written.
    zero: Option<Value>,
}

/// What a proc run gives: its values, and the final value of each `mut` parameter an argument
/// was passed to, by the argument's place among the call's arguments (§6.6).
type Ran = (Vec<Value>, Vec<(usize, Value)>);

/// One step of an assignment's target after its root: a key or field, or a list index.
enum Step {
    Key(String),
    Index(i64),
}

impl<'p> Frame<'p> {
    /// A frame in `file`, of the proc `decl`, with one empty scope.
    fn new(file: FileId, default: bool, decl: Option<&'p ast::Decl>) -> Self {
        Self {
            file,
            scopes: vec![HashMap::new()],
            default,
            decl,
            reads_into: HashMap::new(),
        }
    }

    /// The local `name`, innermost first.
    fn get(&self, name: &str) -> Option<&Local> {
        self.scopes.iter().rev().find_map(|scope| scope.get(name))
    }

    /// The local `name`, innermost first, to change.
    fn get_mut(&mut self, name: &str) -> Option<&mut Local> {
        self.scopes
            .iter_mut()
            .rev()
            .find_map(|scope| scope.get_mut(name))
    }
}

/// The walk of one proc for what it reaches (§5.2): every expression, statement and
/// parameter default, whatever branch would run.
struct Scan<'r, 'p, 'o> {
    resolver: &'r Resolver<'p, 'o>,
    file: FileId,
    /// The names the proc binds so far: its parameters, locals, loop variables and pattern
    /// places. A local cannot reuse a package's or an import's name (§4.3), so one set for
    /// the whole proc tells them apart.
    locals: HashSet<&'p str>,
    events: Vec<Event<'p>>,
    /// The top-level constants and struct constants it reads, in source order.
    reads: Vec<Node<'p>>,
    /// Whether it walked a `test.*` call: a test whose body did is a faked test (§19.3).
    fakes: bool,
}

impl<'p> Scan<'_, 'p, '_> {
    fn found(&mut self, what: impl Into<String>, span: Span) {
        self.found_def(what, None, span);
    }

    /// [`found`](Self::found), a thing a faked test's fakes answer (§19.6).
    fn found_fakeable(&mut self, what: impl Into<String>, span: Span) {
        let found = Found {
            what: what.into(),
            local: None,
            def: None,
            fakeable: true,
            file: self.file,
            span,
        };
        self.events.push(Event::Found(Rc::new(found)));
    }

    /// [`found`](Self::found), a read of the top-level definition at `def`, if one.
    fn found_def(&mut self, what: impl Into<String>, def: Option<(FileId, usize)>, span: Span) {
        let found = Found {
            what: what.into(),
            local: None,
            def,
            fakeable: false,
            file: self.file,
            span,
        };
        self.events.push(Event::Found(Rc::new(found)));
    }

    fn block(&mut self, block: &'p Block) {
        for stmt in &block.stmts {
            self.stmt(stmt);
        }
    }

    fn stmt(&mut self, stmt: &'p Stmt) {
        match &stmt.kind {
            StmtKind::Let { name, value, .. } => {
                self.expr(value);
                self.locals.insert(&name.name);
            }
            StmtKind::LetMany { names, value } => {
                self.expr(value);
                self.locals
                    .extend(names.iter().map(|bound| bound.name.name.as_str()));
            }
            StmtKind::Assign { target, value, .. } => {
                self.expr(target);
                self.expr(value);
            }
            StmtKind::AssignMany { targets, value } => {
                for target in targets {
                    self.expr(target);
                }
                self.expr(value);
            }
            StmtKind::If(stmt) => self.if_stmt(stmt),
            StmtKind::Match(stmt) => self.match_stmt(stmt),
            StmtKind::For(stmt) => self.for_stmt(stmt),
            StmtKind::Parallel { .. } => self.found("a `parallel`", stmt.span),
            StmtKind::With { .. } => self.found("a `with`", stmt.span),
            StmtKind::Jailed { .. } => self.found("a jailed block", stmt.span),
            StmtKind::Shell(_) => self.found_fakeable("a `$` command", stmt.span),
            StmtKind::Return(values) => {
                for value in values {
                    self.expr(value);
                }
            }
            StmtKind::Block(block) => self.block(block),
            StmtKind::Expr(value) => self.expr(value),
            StmtKind::Break | StmtKind::Continue => {}
            // Local definitions are registered after constants are evaluated, so a proc
            // running at load cannot name one.
            StmtKind::Decl(decl) => {
                let name = decl.name.name.clone();
                self.events.push(Event::Found(Rc::new(Found {
                    what: format!("the local definition {name}"),
                    local: Some(name),
                    def: None,
                    fakeable: false,
                    file: self.file,
                    span: decl.name.span,
                })));
            }
        }
    }

    fn if_stmt(&mut self, stmt: &'p IfStmt) {
        self.expr(&stmt.cond);
        self.locals
            .extend(stmt.bindings().into_iter().map(|name| name.name.as_str()));
        self.block(&stmt.then);
        match &stmt.else_ {
            Some(Else::If(next)) => self.if_stmt(next),
            Some(Else::Block(block)) => self.block(block),
            None => {}
        }
    }

    fn match_stmt(&mut self, stmt: &'p MatchStmt) {
        self.expr(&stmt.value);
        for (index, arm) in stmt.arms.iter().enumerate() {
            let bound = stmt.may_bind(index).into_iter();
            self.locals.extend(bound.map(|name| name.name.as_str()));
            if let Some(guard) = &arm.guard {
                self.expr(guard);
            }
            self.stmt(&arm.body);
        }
    }

    fn for_stmt(&mut self, stmt: &'p ForStmt) {
        match &stmt.head.iter {
            ForIter::Expr(iter) => self.expr(iter),
            ForIter::Range { lo, hi } => {
                self.expr(lo);
                self.expr(hi);
            }
        }
        let binds = stmt.head.binds.iter();
        self.locals.extend(binds.map(|bind| bind.name.as_str()));
        self.block(&stmt.body);
    }

    fn expr(&mut self, expr: &'p Expr) {
        match &expr.kind {
            ExprKind::Call { callee, args } => {
                let locals = &self.locals;
                let is_local = |name: &str| locals.contains(name);
                match self.resolver.callee(self.file, &is_local, callee) {
                    Callee::Reaches(what) | Callee::NotAtLoad(what, _) => {
                        self.found(what, callee.span);
                    }
                    Callee::Effect(what) => self.found_fakeable(what, callee.span),
                    Callee::Http(_, shown) | Callee::Fs(_, shown) => {
                        self.found_fakeable(shown, callee.span);
                    }
                    Callee::Fake(_) => self.fakes = true,
                    Callee::Proc(proc) => self.events.push(Event::Calls(proc, expr.span)),
                    // The procs a `list` function calls are called here (§14.24).
                    Callee::Std(f) if f.calls_its_proc() => {
                        match self.resolver.higher_procs(self.file, &is_local, &f, args) {
                            Ok(procs) => self.events.extend(
                                procs.into_iter().map(|proc| Event::Calls(proc, expr.span)),
                            ),
                            Err(arg) => {
                                let shown = self.resolver.text(self.file, arg.span);
                                self.found(format!("the proc value {shown}"), arg.span);
                            }
                        }
                    }
                    Callee::Member(_) | Callee::Builtin(_) | Callee::Std(_) | Callee::Open => {}
                }
                // A callee that is no name chain is an expression of its own.
                let (root, _) = flatten(callee);
                if !matches!(root.kind, ExprKind::Name(_)) {
                    self.expr(root);
                }
                for arg in args {
                    self.expr(&arg.value);
                }
            }
            ExprKind::Shell(_) => self.found_fakeable("a `$` command", expr.span),
            ExprKind::With(_) => self.found("a `with`", expr.span),
            ExprKind::Jailed(_) => self.found("a jailed block", expr.span),
            ExprKind::Parallel(_) => self.found("a `parallel`", expr.span),
            ExprKind::Proc(_) => self.found("a proc written inline", expr.span),
            ExprKind::If(stmt) => self.if_stmt(stmt),
            ExprKind::Match(stmt) => self.match_stmt(stmt),
            ExprKind::Name(name) => self.read(name, None, expr.span),
            ExprKind::Field { .. } => {
                let (root, members) = flatten(expr);
                match &root.kind {
                    ExprKind::Name(name) => self.read(name, Some(members[0].0), root.span),
                    _ => self.expr(root),
                }
            }
            _ => {
                for sub in expr.subexprs() {
                    self.expr(sub);
                }
            }
        }
    }

    /// `name`, read at `span`, with `member` the first member read off it: a constant or
    /// a struct constant, which the proc reads as a value, or a definition, or a package's,
    /// which is not a value a proc computes (§5.2).
    fn read(&mut self, name: &str, member: Option<&Member>, span: Span) {
        if self.locals.contains(name) {
            return;
        }
        let (pkg, decl, span) = match (self.resolver.lookup(self.file, name), member) {
            (Some(Target::Decl { pkg, decl }), _) => (pkg, decl, span),
            (Some(Target::Package(pkg)), Some(member)) => {
                match self
                    .resolver
                    .member_top(self.file, pkg, &member_key(member))
                {
                    Some(top) => (
                        pkg,
                        top.decl,
                        Span::new(span.start, member_span(member).end),
                    ),
                    None => return,
                }
            }
            _ => return,
        };
        if let DeclValue::Def(def) = &decl.value {
            let shown = self.resolver.text(self.file, span);
            let at = self.resolver.top_file(pkg, decl);
            let at = at.map(|file| (file, decl.name.span.start));
            self.found_def(format!("{} \"{shown}\"", def.kind.as_str()), at, span);
        } else if let Some(node) = self.resolver.const_node(self.file, pkg, decl) {
            self.reads.push(node);
        }
    }
}

impl<'p> Resolver<'p, '_> {
    /// What a call at load reads of the machine that loads.
    pub(super) fn load_host(&self) -> LoadHost<'_> {
        LoadHost {
            env: self.opts.env,
            hostname: self.opts.hostname,
            zone: self.opts.zone,
        }
    }

    /// What std function `name` of `ns` gives for `passed` at load, through its twin:
    /// `json.encode` is [`json_encode_at_load`]'s, which asks this resolver for the declared
    /// fields of each struct it writes, and every other function is [`call_at_load`]'s. The
    /// answer is the twin's: `Some(Ok(value))`, `Some(Err(reason))` for a fault, or `None`.
    fn twin(
        &self,
        ns: Option<&str>,
        name: &str,
        passed: Vec<(Option<&str>, Value)>,
    ) -> Option<Result<Value, String>> {
        match (ns, name) {
            (Some("json"), "encode") => {
                json_encode_at_load(passed, &|identity| self.struct_field_names(identity))
            }
            _ => call_at_load(ns, name, passed, &self.load_host()),
        }
    }

    /// Runs each call `expr`, a setting's value or a parameter's default written in `file`, makes
    /// at load (§5.3, §6.2), and records what it gives by the call's span: a top-level proc's or a
    /// std function's that runs at load, `fn.partial`'s too. `site` says which of the two `expr`
    /// is. A call of a local proc is reported, as it is not bound at load, and so is one of a std
    /// function that does not run at load, its arguments unread. Any other call, and `env.get`, is
    /// the IR builder's, and its arguments are searched for calls in turn; code is not, as it
    /// never runs at load.
    pub(crate) fn load_calls_in(&mut self, file: FileId, site: LoadSite<'p>, expr: &'p Expr) {
        match &expr.kind {
            ExprKind::Call { callee, args } => match self.callee(file, &|_| false, callee) {
                Callee::Proc(_) | Callee::Builtin("partial") => {
                    self.record_load_call(file, site, expr.span, callee, args);
                }
                Callee::Std(f) if !(f.ns == Some("env") && f.name == "get") => {
                    self.record_load_call(file, site, expr.span, callee, args);
                }
                Callee::NotAtLoad(name, random) => {
                    self.push(file, std_not_at_load(expr.span, &name, random));
                }
                Callee::Effect(name) => self.push(file, std_not_at_load(expr.span, name, false)),
                Callee::Http(_, shown) | Callee::Fs(_, shown) => {
                    self.push(file, std_not_at_load(expr.span, &shown, false));
                }
                _ => {
                    if let Some(name) = self.local_proc(file, callee) {
                        self.push(file, local_proc_at_load(expr.span, name));
                    }
                    for arg in args {
                        self.load_calls_in(file, site, &arg.value);
                    }
                }
            },
            ExprKind::If(_)
            | ExprKind::Match(_)
            | ExprKind::With(_)
            | ExprKind::Jailed(_)
            | ExprKind::Parallel(_)
            | ExprKind::Shell(_) => {}
            _ => {
                for sub in expr.subexprs() {
                    self.load_calls_in(file, site, sub);
                }
            }
        }
    }

    /// Runs `callee(args)`, a call at `span` of `file` that a setting or a parameter's default
    /// makes, as `site` says, as a constant's call runs, and records its value. A `fail(…)` on
    /// the right of `??` in its arguments fails the load in a setting alone, as a default stands
    /// in only for an argument a call leaves out. Its arguments' reads count against one value's
    /// bound and the load's, as a constant's do (§4.1).
    fn record_load_call(
        &mut self,
        file: FileId,
        site: LoadSite<'p>,
        span: Span,
        callee: &'p Expr,
        args: &'p [Arg],
    ) {
        let (calls, owner) = match site {
            LoadSite::Setting(owner) => (Calls::ProcsAndFallbacks, owner),
            LoadSite::Default => (Calls::Procs, None),
        };
        // The walk reported every name in the call already.
        let cx = Cx {
            file,
            local: true,
            calls,
            setting: true,
        };
        let outer = std::mem::take(&mut self.memo.charge);
        let value = self.load_call(cx, span, callee, args, owner);
        let charge = std::mem::replace(&mut self.memo.charge, outer);
        let over = match (charge.copied.over(), charge.crossed) {
            (Some(over), _) => Some((over, Bound::Value)),
            (None, crossed) => crossed.map(|over| (over, Bound::Reads)),
        };
        if let Some((over, bound)) = over {
            self.push(file, value_too_large(span, over, bound));
        } else if let Some(value) = value {
            self.load_calls.insert((file, span), value);
        }
    }

    /// The span of the call `expr`, written in `file`, and its arguments, when it is a
    /// `fail(…)` through any parentheses: on the right of `??`, the fallback that fails the
    /// load (§5.2).
    pub(super) fn fallback_fail(&self, file: FileId, expr: &'p Expr) -> Option<(Span, &'p [Arg])> {
        let call = strip_parens(expr);
        let ExprKind::Call { callee, args } = &call.kind else {
            return None;
        };
        matches!(
            self.callee(file, &|_| false, callee),
            Callee::Builtin("fail")
        )
        .then_some((call.span, args.as_slice()))
    }

    /// `callee(args)`, called at `span` in a top-level constant's value, or in a setting of
    /// `reader`: a std function that runs at load, over its arguments evaluated as the
    /// constant's value is, or a top-level proc, run at load. A proc that reads `reader`
    /// back is a cycle. A local proc, in a setting or a default, is reported as not bound at
    /// load, and a std function that does not run at load as one that cannot. A `fail(…)` in
    /// a constant runs only as the right side of `??`, which the evaluator takes before it
    /// gets here, so one that gets here is refused. Any other call is reported as not known
    /// at load.
    pub(super) fn load_call(
        &mut self,
        cx: Cx,
        span: Span,
        callee: &'p Expr,
        args: &'p [Arg],
        reader: Option<&'p ast::Decl>,
    ) -> Option<Value> {
        // What `int` before a `.` names here is recorded for the checker, which types the
        // call by it (§3.4): no code walk reaches a constant's own value.
        let brackets = self.type_brackets(cx.file, &|_| false, callee);
        let (root, members) = flatten(brackets.map_or(callee, |(base, _)| base));
        if let (ExprKind::Name(name), false) = (&root.kind, members.is_empty()) {
            self.lookup_root_at(cx.file, name, root.span);
        }
        // The type a top-level constant's `json.decode[T]` writes is recorded for the checker,
        // which no code walk gives it, even when the load only checks (§3.7).
        if let (Some((base, index)), false) = (brackets, cx.local) {
            self.std_type_argument(cx.file, base, index);
        }
        let found = self.callee(cx.file, &|_| false, callee);
        match found {
            Callee::Proc(_) | Callee::Std(_) => {}
            Callee::Builtin("partial") => return self.load_partial(cx, args),
            // A setting's walk reports only the ones it never hands here: it records no such
            // call, and reads no argument of a call it records.
            Callee::NotAtLoad(name, random) => {
                self.push(cx.file, std_not_at_load(span, &name, random));
                return None;
            }
            Callee::Effect(name) => {
                self.push(cx.file, std_not_at_load(span, name, false));
                return None;
            }
            Callee::Http(_, shown) | Callee::Fs(_, shown) => {
                self.push(cx.file, std_not_at_load(span, &shown, false));
                return None;
            }
            Callee::Builtin("fail") if !cx.setting => {
                self.push(cx.file, fail_outside_a_fallback(span));
                return None;
            }
            // The checker's: `inspect` and a `test.*` call are only for tests.
            Callee::Builtin("inspect") | Callee::Fake(_) => return None,
            _ if cx.setting => {
                if let Some(name) = self.local_proc(cx.file, callee) {
                    self.push(cx.file, local_proc_at_load(span, name));
                }
                return None;
            }
            _ => return self.not_load_time(cx, span, "a call"),
        }
        let call = self.text(cx.file, callee.span);
        if !self.opts.evaluation.computes() {
            // Nothing runs: its arguments are walked first, as a load evaluates them, so every
            // name in them resolves, and then what refuses the call, which needs no value. An
            // `list` function's procs are looked at only when its arguments report no error,
            // as a load stops at an argument without a value before it looks at them.
            let before = self.errors();
            for arg in args {
                self.eval(cx, &arg.value);
            }
            match found {
                Callee::Proc(proc) => {
                    self.refused_at_load(cx.file, span, call, reader, proc, None);
                }
                Callee::Std(f) if f.calls_its_proc() && self.errors() == before => {
                    self.higher_procs_at_load(cx, span, call, reader, &f, args);
                }
                _ => {}
            }
            return None;
        }
        // Every value is evaluated, so every name in them resolves.
        let values: Vec<Option<Value>> = args.iter().map(|arg| self.eval(cx, &arg.value)).collect();
        let proc = match found {
            Callee::Proc(proc) => proc,
            Callee::Std(f) => {
                let mut passed = passed(args, values.into_iter().collect::<Option<Vec<_>>>()?);
                if f.takes_a_type() {
                    // A bare `json.decode(text)` has no typed local to read its type from here,
                    // which the checker reports.
                    let ty = brackets.and_then(|(_, index)| parser::expr_type(index))?;
                    return match self.decode_at_load(cx.file, callee.span, &ty, passed) {
                        Some(Ok(value)) => Some(value),
                        Some(Err(reason)) => {
                            self.push(cx.file, failed_at_load(span, call, &reason));
                            None
                        }
                        None => None,
                    };
                }
                if f.ns == Some("math") && f.name == "sum" {
                    match self.sum_args(cx.file, None, args, &mut passed) {
                        Ok(()) => {}
                        Err(Stop::NoItemType) => {
                            self.push(cx.file, no_item_type_at_load(span, call));
                            return None;
                        }
                        Err(_) => return None,
                    }
                }
                if f.calls_its_proc() {
                    let procs = self.higher_procs_at_load(cx, span, call, reader, &f, args)?;
                    // A call before this one ran past the load's steps, and said so.
                    if self.memo.steps > MAX_LOAD_STEPS {
                        return None;
                    }
                    return match self.at_top(|this| this.higher_call(&f, &procs, passed)) {
                        Ok(value) => Some(value),
                        Err(stop) => {
                            self.stopped_at_load(cx.file, span, call, stop);
                            None
                        }
                    };
                }
                return match self.twin(f.ns, f.name, passed) {
                    Some(Ok(value)) => Some(value),
                    Some(Err(reason)) => {
                        self.push(cx.file, failed_at_load(span, call, &reason));
                        None
                    }
                    None => None,
                };
            }
            Callee::Member(_)
            | Callee::Builtin(_)
            | Callee::NotAtLoad(..)
            | Callee::Effect(_)
            | Callee::Http(..)
            | Callee::Fs(..)
            | Callee::Fake(_)
            | Callee::Reaches(_)
            | Callee::Open => return None,
        };
        // A call before this one ran past the load's steps, and said so.
        if self.memo.steps > MAX_LOAD_STEPS {
            return None;
        }
        if self.refused_at_load(cx.file, span, call, reader, proc, None) {
            return None;
        }
        let passed = passed(args, values.into_iter().collect::<Option<Vec<_>>>()?);
        let stop = match self.at_top(|this| this.run_proc(proc, passed)) {
            Ok(mut values) if values.len() == 1 => return values.pop(),
            // A proc that gives no value, or several, is the checker's.
            Ok(_) => return None,
            Err(stop) => stop,
        };
        self.stopped_at_load(cx.file, span, call, stop);
        None
    }

    /// The procs the `list` function `f`, called as `call` at `span` with `args` in `cx`, calls
    /// at load (§14.24), or `None` when the call is refused there, and reported: a proc value that
    /// names no top-level proc is not known at load, and a proc refused as
    /// [`refused_at_load`](Self::refused_at_load) says refuses the call.
    fn higher_procs_at_load(
        &mut self,
        cx: Cx,
        span: Span,
        call: &str,
        reader: Option<&'p ast::Decl>,
        f: &StdFn,
        args: &'p [Arg],
    ) -> Option<Vec<ProcAt<'p>>> {
        let procs = match self.higher_procs(cx.file, &|_| false, f, args) {
            Ok(procs) => procs,
            Err(arg) => {
                let shown = format!("the proc value {}", self.text(cx.file, arg.span));
                self.not_load_time(cx, arg.span, &shown);
                return None;
            }
        };
        for &proc in &procs {
            if self.refused_at_load(cx.file, span, call, reader, proc, Some(call)) {
                return None;
            }
        }
        Some(procs)
    }

    /// Whether `proc`, which the call `call` at `span` in `file` runs at load, is refused
    /// there, and reported: as a cycle when what it reaches is a read of `reader`, the
    /// definition whose setting calls it, and otherwise as reaching what does not only
    /// compute, through `via` first when the call reaches it through a `list` function. A
    /// top-level proc reads none of the local definitions in scope at the call.
    fn refused_at_load(
        &mut self,
        file: FileId,
        span: Span,
        call: &str,
        reader: Option<&'p ast::Decl>,
        proc: ProcAt<'p>,
        via: Option<&str>,
    ) -> bool {
        let Some(found) = self.at_top(|this| this.reach(proc, ReachMode::All)) else {
            return false;
        };
        let cycle = reader.and_then(|reader| self.read_back(file, span, reader, proc, &found));
        if let Some(cycle) = cycle {
            self.push(file, cycle);
            return true;
        }
        let source = self.program.source(found.file);
        let at = format!(
            "{}:{}",
            source.path(),
            source.position(found.span.start).line
        );
        let mut chain: Vec<&str> = via.into_iter().collect();
        chain.extend(self.reach_chain(proc, ReachMode::All));
        self.push(file, reaches_at_load(span, call, &found, &at, &chain));
        true
    }

    /// Reports `stop`, why the call `call` at `span` in `file` stopped at load before it gave
    /// a value; a stop the checker or the resolver reports says nothing.
    fn stopped_at_load(&mut self, file: FileId, span: Span, call: &str, stop: Stop) {
        let diagnostic = match stop {
            Stop::Fail(reason) => failed_at_load(span, call, &reason),
            Stop::Steps => past_the_steps(span, call),
            Stop::Nested => nests_too_deep(span, call),
            Stop::TooLarge(over) => value_too_large(span, over, Bound::Value),
            Stop::TooDeep => value_too_deep(span),
            Stop::NoItemType => no_item_type_at_load(span, call),
            Stop::TypeParameter {
                decode,
                param,
                proc,
            } => decode_type_parameter_at_load(span, call, &decode, &param, &proc),
            Stop::Stuck | Stop::Return(_) | Stop::Break | Stop::Continue => return,
        };
        self.push(file, diagnostic);
    }

    /// The cycle error at `span` when `found`, what `proc` reaches, is a read of `reader`, the
    /// definition declared in `file` whose setting calls `proc`. Its chain names `reader`,
    /// each proc the read goes through, and `reader` again.
    fn read_back(
        &self,
        file: FileId,
        span: Span,
        reader: &'p ast::Decl,
        proc: ProcAt<'p>,
        found: &Found,
    ) -> Option<Diagnostic> {
        let DeclValue::Def(def) = &reader.value else {
            return None;
        };
        if found.def != Some((file, reader.name.span.start)) {
            return None;
        }
        let name = identity(self.file_pkg[&file], &reader.name.name);
        let mut chain = vec![name.as_str()];
        chain.extend(self.reach_chain(proc, ReachMode::All));
        chain.push(&name);
        Some(definition_cycle(span, def.kind.as_str(), &chain))
    }

    /// What `callee`, written in `file`, is as a proc running at load takes it, a name
    /// `is_local` holds being a local's. Looked up without recording a use, as nothing is
    /// reported here.
    fn callee(
        &self,
        file: FileId,
        is_local: &dyn Fn(&str) -> bool,
        callee: &'p Expr,
    ) -> Callee<'p> {
        // A proc's call writes its types in brackets (§8.7), which change nothing it
        // computes, and so does a std function's that takes a type (§3.7), `json.decode[T]`,
        // which [`type_brackets`](Self::type_brackets) reads.
        let callee = match &callee.kind {
            ExprKind::Index { base, .. }
                if self.names_a_proc(file, is_local, base)
                    || self.std_takes_a_type(file, is_local, base) =>
            {
                base
            }
            _ => callee,
        };
        let (root, members) = flatten(callee);
        let value = || Callee::Reaches(format!("the proc value {}", self.text(file, callee.span)));
        let name = match &root.kind {
            // A member's word called, which no value of its spelling is in scope to be (§5.2).
            ExprKind::Name(name)
                if members.is_empty()
                    && !is_local(name)
                    && self.unbound_member_word(file, name) =>
            {
                return Callee::Member(name.clone())
            }
            ExprKind::Name(name) if name == "_" => return Callee::Open,
            ExprKind::Name(name) if !is_local(name) => name,
            _ => return value(),
        };
        let shown = self.text(file, root.span);
        let members: Vec<&Member> = members.iter().map(|(member, _)| *member).collect();
        // `int` before a `.` is its std package, not the prelude's conversion (§3.4).
        let target = if members.is_empty() {
            self.lookup(file, name)
        } else {
            self.lookup_root(file, name)
        };
        match (target, members.as_slice()) {
            (Some(Target::Prelude("fail")), []) => Callee::Builtin("fail"),
            // Only a test runs it, so nothing at load does, and the checker reports one that
            // is not in a test.
            (Some(Target::Prelude("inspect")), []) => Callee::Builtin("inspect"),
            // What a faked test's fakes answer (§19.6); everywhere else it does not run at load.
            (Some(Target::Prelude(p @ ("sh" | "exec"))), []) => Callee::Effect(p),
            (Some(Target::Prelude(p)), []) => match stdlib::lookup(None, p) {
                Some(f) if f.at_load => Callee::Std(*f),
                Some(_) => Callee::NotAtLoad(p.to_owned(), false),
                None => Callee::Reaches(p.to_owned()),
            },
            (Some(Target::Decl { pkg, decl }), []) => self.decl_callee(pkg, decl, shown, value),
            // An alias of an enum builds its members as the enum does (§5.12).
            (Some(Target::Decl { pkg, decl }), [member])
                if matches!(self.enum_of(file, pkg, decl).1.value, DeclValue::Enum(_)) =>
            {
                Callee::Member(member_key(member))
            }
            (Some(Target::Decl { decl, .. }), _) => match &decl.value {
                DeclValue::Def(def) => {
                    Callee::Reaches(format!("{} \"{shown}\"", def.kind.as_str()))
                }
                DeclValue::Const(_) | DeclValue::StructBody(_) => value(),
                _ => Callee::Open,
            },
            (Some(Target::Package(pkg)), [member, rest @ ..]) => {
                let Some(top) = self.member_top(file, pkg, &member_key(member)) else {
                    return Callee::Open;
                };
                match (rest, &self.enum_of(file, pkg, top.decl).1.value) {
                    ([], _) => {
                        let shown = self.text(file, callee.span);
                        self.decl_callee(pkg, top.decl, shown, value)
                    }
                    ([member], DeclValue::Enum(_)) => Callee::Member(member_key(member)),
                    (_, DeclValue::Def(def)) => Callee::Reaches(format!(
                        "{} \"{shown}.{}\"",
                        def.kind.as_str(),
                        member_key(member)
                    )),
                    (_, DeclValue::Const(_) | DeclValue::StructBody(_)) => value(),
                    _ => Callee::Open,
                }
            }
            (Some(Target::Std("fn")), [Member::Name(member)]) if member.name == "partial" => {
                Callee::Builtin("partial")
            }
            (Some(Target::Std(ns)), [Member::Name(member)]) => {
                match stdlib::find(Some(ns), &member.name, self.program.agents) {
                    Some(f) if f.only_for_tests() => Callee::Fake(f),
                    // What a faked test's HTTP fakes answer (§19.6); everywhere else it does not
                    // run at load.
                    Some(f) if f.answered_by_http_fakes() => {
                        Callee::Http(f, self.text(file, callee.span).to_owned())
                    }
                    // What a faked test's file system answers (§19.6), likewise.
                    Some(f) if f.answered_by_fake_fs() => {
                        Callee::Fs(f, self.text(file, callee.span).to_owned())
                    }
                    Some(f) if f.at_load => Callee::Std(f),
                    Some(f) => {
                        Callee::NotAtLoad(self.text(file, callee.span).to_owned(), f.is_random())
                    }
                    None => Callee::Open,
                }
            }
            (Some(Target::Plugin), [_]) => Callee::Reaches(self.text(file, callee.span).to_owned()),
            _ => Callee::Open,
        }
    }

    /// Whether `expr`, written in `file`, names a proc by its name or through its package, a
    /// name `is_local` holds being a local's.
    fn names_a_proc(&self, file: FileId, is_local: &dyn Fn(&str) -> bool, expr: &Expr) -> bool {
        let (root, members) = flatten(expr);
        let ExprKind::Name(name) = &root.kind else {
            return false;
        };
        if is_local(name) {
            return false;
        }
        let decl = match (self.lookup_root(file, name), members.as_slice()) {
            (Some(Target::Decl { decl, .. }), []) => decl,
            (Some(Target::Package(pkg)), [(member, _)]) => {
                match self.member_top(file, pkg, &member_key(member)) {
                    Some(top) => top.decl,
                    None => return false,
                }
            }
            _ => return false,
        };
        matches!(decl.value, DeclValue::Proc(_))
    }

    /// Whether `expr`, written in `file`, names a std function that takes a type in brackets
    /// (§3.7), `json.decode`, a name `is_local` holds being a local's.
    fn std_takes_a_type(&self, file: FileId, is_local: &dyn Fn(&str) -> bool, expr: &Expr) -> bool {
        let ExprKind::Field {
            base,
            member: Member::Name(member),
        } = &expr.kind
        else {
            return false;
        };
        let ExprKind::Name(name) = &base.kind else {
            return false;
        };
        if is_local(name) {
            return false;
        }
        let Some(Target::Std(ns)) = self.lookup_root(file, name) else {
            return false;
        };
        stdlib::find(Some(ns), &member.name, self.program.agents).is_some_and(|f| f.takes_a_type())
    }

    /// The callee and the brackets of `callee`, written in `file`, when it is a std function
    /// that takes a type with its type in brackets: `json.decode` and `list[Row]` of
    /// `json.decode[list[Row]]`.
    fn type_brackets(
        &self,
        file: FileId,
        is_local: &dyn Fn(&str) -> bool,
        callee: &'p Expr,
    ) -> Option<(&'p Expr, &'p Expr)> {
        let ExprKind::Index { base, index } = &callee.kind else {
            return None;
        };
        self.std_takes_a_type(file, is_local, base)
            .then_some((&**base, &**index))
    }

    /// The name of the local proc `callee`, written in `file`, calls by its name, which no
    /// call at load runs, as it is bound only where its block runs.
    fn local_proc(&self, file: FileId, callee: &'p Expr) -> Option<&'p str> {
        let ExprKind::Name(name) = &callee.kind else {
            return None;
        };
        let Some(Target::Decl { pkg, decl }) = self.lookup(file, name) else {
            return None;
        };
        let local = matches!(decl.value, DeclValue::Proc(_)) && self.top_file(pkg, decl).is_none();
        local.then_some(name.as_str())
    }

    /// What `decl` of `pkg`, called as the text `shown`, is as a callee at load; `value` is
    /// a call through a value.
    fn decl_callee(
        &self,
        pkg: &'p str,
        decl: &'p ast::Decl,
        shown: &str,
        value: impl Fn() -> Callee<'p>,
    ) -> Callee<'p> {
        match &decl.value {
            DeclValue::Proc(proc) => match self.top_file(pkg, decl) {
                Some(file) => Callee::Proc(ProcAt {
                    pkg,
                    file,
                    decl,
                    proc,
                }),
                None => Callee::Open,
            },
            DeclValue::Def(def) => Callee::Reaches(format!("{} \"{shown}\"", def.kind.as_str())),
            DeclValue::Const(_) | DeclValue::StructBody(_) => value(),
            _ => Callee::Open,
        }
    }

    /// The qualified identity of `proc` (§3.6).
    pub(super) fn proc_identity(&self, proc: ProcAt<'p>) -> String {
        self.main_identity(proc.decl)
            .unwrap_or_else(|| identity(proc.pkg, &proc.decl.name.name))
    }

    /// What `root` reaches at load that does not only compute, memoized: the first event in
    /// source order of its scan that is a thing found, or a call of a proc that reaches one.
    /// Worked out over the procs `root` calls, each scanned once, a component of procs that
    /// call each other at a time, callees first, so a call chain of any length is scanned in
    /// constant stack.
    ///
    /// With [`Unfaked`](ReachMode::Unfaked) a thing a faked test's fakes answer is not found,
    /// and the reach is kept apart, in [`Memo::faked`](super::Memo).
    fn reach(&mut self, root: ProcAt<'p>, mode: ReachMode) -> Option<Rc<Found>> {
        if !self.is_settled(root.key(), mode) {
            for component in self.components(root, mode) {
                self.settle(component, mode);
            }
        }
        let reach = self.reach_of(root.key(), mode)?;
        Some(Rc::clone(&reach.found))
    }

    /// Whether the proc at `key` has its reach worked out in `mode`.
    fn is_settled(&self, key: (FileId, usize), mode: ReachMode) -> bool {
        match mode {
            ReachMode::All => self.memo.procs.contains_key(&key),
            ReachMode::Unfaked => self.memo.faked.contains_key(&key),
        }
    }

    /// What the proc at `key` reaches in `mode`, once settled.
    fn reach_of(&self, key: (FileId, usize), mode: ReachMode) -> Option<&Reach> {
        match mode {
            ReachMode::All => self.memo.procs.get(&key)?.reach.as_ref(),
            ReachMode::Unfaked => self.memo.faked.get(&key)?.as_ref(),
        }
    }

    /// The procs `root` calls, itself included, that no earlier reach settled, each scanned
    /// once, as the strongly connected components of their calls, a component's callees
    /// outside it in components before it (Tarjan's, on a work stack).
    fn components(&self, root: ProcAt<'p>, mode: ReachMode) -> Vec<Vec<Visit<'p>>> {
        // The procs entered whose component is not yet found, and those whose component is.
        let mut visits: HashMap<(FileId, usize), Visit<'p>> = HashMap::new();
        let mut closed: HashSet<(FileId, usize)> = HashSet::new();
        let mut order = 0;
        let mut open: Vec<(FileId, usize)> = Vec::new();
        let mut walk: Vec<(FileId, usize)> = Vec::new();
        let mut out = Vec::new();
        let mut enter = |proc: ProcAt<'p>, visits: &mut HashMap<_, _>, open: &mut Vec<_>| {
            let (events, reads) = self.scan(proc);
            visits.insert(
                proc.key(),
                Visit {
                    proc,
                    events,
                    reads,
                    next: 0,
                    order,
                    low: order,
                },
            );
            order += 1;
            open.push(proc.key());
            proc.key()
        };
        walk.push(enter(root, &mut visits, &mut open));
        while let Some(&at) = walk.last() {
            let visit = visits.get_mut(&at).expect("a walked proc was entered");
            let event = visit.events.get(visit.next).map(|event| match event {
                Event::Calls(proc, _) => Some(*proc),
                Event::Found(_) => None,
            });
            visit.next += 1;
            match event {
                Some(Some(proc))
                    if self.is_settled(proc.key(), mode) || closed.contains(&proc.key()) => {}
                Some(Some(proc)) => match visits.get(&proc.key()).map(|entered| entered.order) {
                    None => walk.push(enter(proc, &mut visits, &mut open)),
                    Some(order) => {
                        let visit = visits.get_mut(&at).expect("a walked proc was entered");
                        visit.low = visit.low.min(order);
                    }
                },
                Some(None) => {}
                None => {
                    walk.pop();
                    let (low, order) = (visits[&at].low, visits[&at].order);
                    if let Some(up) = walk.last() {
                        let up = visits.get_mut(up).expect("a walked proc was entered");
                        up.low = up.low.min(low);
                    }
                    if low == order {
                        let mut component = Vec::new();
                        while let Some(key) = open.pop() {
                            let visit = visits.remove(&key).expect("an open proc was entered");
                            closed.insert(key);
                            component.push(visit);
                            if key == at {
                                break;
                            }
                        }
                        component.reverse();
                        out.push(component);
                    }
                }
            }
        }
        out
    }

    /// Memoizes what each proc of `component` reaches, its callees outside it settled. A proc
    /// that calls no proc of its component reaches its first event in source order that is a
    /// thing found or a call of a proc that reaches one. The procs of a cycle reach something
    /// together or not at all, since each calls the rest: one whose own events reach something
    /// outside the cycle takes the first of those, and each other takes, a round later, its
    /// first event that does or that calls a proc of the cycle an earlier round settled, so the
    /// chain [`reach_chain`] follows always ends.
    ///
    /// [`reach_chain`]: Self::reach_chain
    fn settle(&mut self, component: Vec<Visit<'p>>, mode: ReachMode) {
        let members: HashMap<(FileId, usize), usize> = component
            .iter()
            .enumerate()
            .map(|(i, visit)| (visit.proc.key(), i))
            .collect();
        let mut reaches: Vec<Option<Reached>> = vec![None; component.len()];
        loop {
            let settled: Vec<bool> = reaches.iter().map(Option::is_some).collect();
            let mut changed = false;
            for (i, visit) in component.iter().enumerate() {
                if settled[i] {
                    continue;
                }
                let first = visit.events.iter().find_map(|event| match event {
                    Event::Found(found) if mode == ReachMode::Unfaked && found.fakeable => None,
                    Event::Found(found) => Some((Rc::clone(found), None)),
                    Event::Calls(callee, _) => {
                        let key = callee.key();
                        let found = match members.get(&key) {
                            Some(&j) if settled[j] => reaches[j].as_ref().map(|r| &r.0),
                            Some(_) => None,
                            None => self.reach_of(key, mode).map(|reach| &reach.found),
                        };
                        found.map(|found| (Rc::clone(found), Some(key)))
                    }
                });
                if first.is_some() {
                    reaches[i] = first;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for (visit, reach) in component.into_iter().zip(reaches) {
            let reach = reach.map(|(found, through)| Reach {
                proc: self.proc_identity(visit.proc),
                found,
                through,
            });
            // What a faked test's reach settles is kept apart, and holds no more than the reach.
            if mode == ReachMode::Unfaked {
                self.memo.faked.insert(visit.proc.key(), reach);
                continue;
            }
            let calls = visit
                .events
                .into_iter()
                .filter_map(|event| match event {
                    Event::Calls(callee, _) => Some(callee),
                    Event::Found(_) => None,
                })
                .collect();
            let scanned = Scanned {
                reach,
                reads: visit.reads,
                calls,
            };
            self.memo.procs.insert(visit.proc.key(), scanned);
        }
    }

    /// The top-level constants and struct constants read by the procs `expr`, a top-level
    /// constant's value written in `file`, calls, each with the procs it is read through,
    /// the called one first: the reads of each called proc that only computes, and of every
    /// proc it calls, whatever branch would run, to [`MAX_DEPTH`] calls deep, past which no
    /// call runs. Each is evaluated before the constant, so a chain of constants that call
    /// procs evaluates in constant stack, and one being evaluated is a cycle.
    pub(super) fn call_deps(
        &mut self,
        file: FileId,
        expr: &'p Expr,
    ) -> Vec<(Node<'p>, Vec<ProcAt<'p>>)> {
        let mut called = Vec::new();
        self.called_procs(file, expr, &mut called);
        let mut deps = Vec::new();
        let mut seen = HashSet::new();
        for proc in called {
            if self.reach(proc, ReachMode::All).is_none() {
                self.proc_deps(proc, &mut Vec::new(), &mut seen, &mut deps);
            }
        }
        deps
    }

    /// The top-level procs `expr`, written in `file`, calls, in source order, those a `list`
    /// function calls among them (§14.24).
    fn called_procs(&self, file: FileId, expr: &'p Expr, out: &mut Vec<ProcAt<'p>>) {
        if let ExprKind::Call { callee, args } = &expr.kind {
            match self.callee(file, &|_| false, callee) {
                Callee::Proc(proc) => out.push(proc),
                Callee::Std(f) if f.calls_its_proc() => {
                    out.extend(
                        self.higher_procs(file, &|_| false, &f, args)
                            .unwrap_or_default(),
                    );
                }
                _ => {}
            }
        }
        expr.each_subexpr(|sub| self.called_procs(file, sub, out));
    }

    /// Adds to `deps` what `proc`, called through `path`, reads, and what every proc it
    /// calls reads, each proc once.
    fn proc_deps(
        &self,
        proc: ProcAt<'p>,
        path: &mut Vec<ProcAt<'p>>,
        seen: &mut HashSet<(FileId, usize)>,
        deps: &mut Vec<(Node<'p>, Vec<ProcAt<'p>>)>,
    ) {
        if path.len() >= MAX_DEPTH || !seen.insert(proc.key()) {
            return;
        }
        let Some(scanned) = self.memo.procs.get(&proc.key()) else {
            return;
        };
        path.push(proc);
        deps.extend(scanned.reads.iter().map(|&node| (node, path.clone())));
        for &callee in &scanned.calls {
            self.proc_deps(callee, path, seen, deps);
        }
        path.pop();
    }

    /// The procs `root`'s reach goes through, by identity, `root` first and the one that
    /// holds what it reaches last.
    fn reach_chain(&self, root: ProcAt<'p>, mode: ReachMode) -> Vec<&str> {
        let mut chain = Vec::new();
        let mut at = Some(root.key());
        while let Some(reach) = at.and_then(|key| self.reach_of(key, mode)) {
            chain.push(reach.proc.as_str());
            at = reach.through;
        }
        chain
    }

    /// The events of `proc`'s parameter defaults and body, and the top-level constants and
    /// struct constants they read, each in source order.
    fn scan(&self, proc: ProcAt<'p>) -> (Vec<Event<'p>>, Vec<Node<'p>>) {
        let mut scan = Scan {
            resolver: self,
            file: proc.file,
            locals: HashSet::new(),
            events: Vec::new(),
            reads: Vec::new(),
            fakes: false,
        };
        for param in &proc.proc.params {
            if let Some(default) = &param.default {
                scan.expr(default);
            }
            scan.locals.insert(&param.name.name);
        }
        scan.block(&proc.proc.body);
        (scan.events, scan.reads)
    }

    /// Checks that every loaded test reaches nothing that does not only compute (§3.8): a
    /// test runs as a proc a constant calls does, so `sh`, `exec`, a `$` line, an agent, a
    /// `with` or any call that does not run at load is the load's error, at the first such
    /// thing in the test's body or the call of the first proc that reaches one. A test whose
    /// own body calls a `test.*` function is a faked test: its fakes answer `sh`, `exec` and
    /// `$` lines and the net calls, and its file system the `fs` calls but the withables and
    /// `path.abs` and `path.home`, so those are not what it reaches (§19.3).
    pub(crate) fn check_tests(&mut self) {
        let program = self.program;
        for file in program.loaded_files() {
            for item in &file.ast.items {
                if let ast::Item::Test(test) = item {
                    self.check_test(file.id, test);
                }
            }
        }
    }

    /// [`check_tests`](Self::check_tests) for `test`, written in `file`.
    fn check_test(&mut self, file: FileId, test: &'p ast::Test) {
        let outer = self.in_test.replace(self.file_pkg[&file]);
        let mut walked = Scan {
            resolver: self,
            file,
            locals: HashSet::new(),
            events: Vec::new(),
            reads: Vec::new(),
            fakes: false,
        };
        walked.block(&test.body);
        let (events, faked) = (walked.events, walked.fakes);
        let mode = if faked {
            ReachMode::Unfaked
        } else {
            ReachMode::All
        };
        for event in events {
            let (place, found, through) = match event {
                Event::Found(found) if faked && found.fakeable => continue,
                Event::Found(found) => (found.span, found, None),
                Event::Calls(proc, call) => {
                    let Some(found) = self.at_top(|this| this.reach(proc, mode)) else {
                        continue;
                    };
                    (call, found, Some(proc))
                }
            };
            let source = self.program.source(found.file);
            let at = format!(
                "{}:{}",
                source.path(),
                source.position(found.span.start).line
            );
            let chain: Vec<&str> =
                through.map_or_else(Vec::new, |proc| self.reach_chain(proc, mode));
            self.push(file, test_reaches(place, &test.name, &found, &at, &chain));
            break;
        }
        self.in_test = outer;
    }

    /// Runs each loaded test selected by `names`, in load order, as a proc with no parameters
    /// that a constant calls (§3.8): a test whose name holds any of `names`, or every test
    /// when there are none. Each runs on a full step budget of its own and the reads the
    /// constants left, and charges neither the load nor another test. The outcomes are
    /// [`Resolved::tests`](crate::Resolved::tests).
    pub(crate) fn run_tests(&mut self, names: &[String]) {
        let program = self.program;
        for file in program.loaded_files() {
            for item in &file.ast.items {
                let ast::Item::Test(test) = item else {
                    continue;
                };
                let selected =
                    names.is_empty() || names.iter().any(|name| test.name.contains(name.as_str()));
                if selected {
                    let outer = self.in_test.replace(self.file_pkg[&file.id]);
                    self.run_test(file.id, test);
                    self.in_test = outer;
                }
            }
        }
    }

    /// Runs `test`, written in `file`, and records how it ended: it passes when its body ends
    /// or returns, and fails at the first `fail(…)` or fault, at the innermost statement then
    /// running. A body the checker or the resolver stops, which they report, is recorded as
    /// nothing.
    fn run_test(&mut self, file: FileId, test: &'p ast::Test) {
        let package = self.file_pkg[&file];
        let memo = &mut self.memo;
        let saved = (memo.steps, memo.nesting, memo.reads, memo.charge);
        memo.steps = 0;
        memo.nesting = 0;
        memo.charge = Charge::default();
        memo.failed_at = None;
        let snapshots = self.snapshots.len();
        self.reached.clear();
        // A test sets its own fakes as it runs, and none outlives it (§19.6).
        self.fakes = Some(Fakes::default());
        let out = self.at_top(|this| {
            let mut frame = Frame::new(file, false, None);
            this.run_block(&mut frame, &test.body, false)
        });
        self.fakes = None;
        let memo = &mut self.memo;
        (memo.steps, memo.nesting, memo.reads, memo.charge) = saved;
        // A test that does not pass writes nothing: what it recorded before it stopped is
        // not the whole of what it would write.
        if !matches!(out, Ok(_) | Err(Stop::Return(_))) {
            self.snapshots.truncate(snapshots);
        }
        let failure = match out {
            Ok(_) | Err(Stop::Return(_)) => None,
            Err(Stop::Stuck | Stop::Break | Stop::Continue) => return,
            Err(stop) => {
                let reason = stop.reason().unwrap_or_default();
                let (file, span) = self.memo.failed_at.take().unwrap_or((file, test.span));
                Some(TestStop { reason, file, span })
            }
        };
        let (package, name) = (package.to_owned(), test.name.clone());
        self.tests.push(TestRan {
            package,
            name,
            failure,
        });
    }

    /// Runs `proc` with `args`, each named or not, in a frame of its own: its values, one
    /// for a proc of one return type. A proc may call itself, bounded as every call is by
    /// [`nest`](Self::nest).
    fn run_proc(
        &mut self,
        proc: ProcAt<'p>,
        args: Vec<(Option<&'p str>, Value)>,
    ) -> Flow<Vec<Value>> {
        self.run_proc_changing(proc, args).map(|(values, _)| values)
    }

    /// [`run_proc`](Self::run_proc), also giving the final value of each `mut` parameter, by
    /// the place in `args` of the argument it took (§6.6).
    fn run_proc_changing(
        &mut self,
        proc: ProcAt<'p>,
        args: Vec<(Option<&'p str>, Value)>,
    ) -> Flow<Ran> {
        self.nest()?;
        let out = self.run_body(proc, args);
        self.memo.nesting -= 1;
        out
    }

    /// `proc`'s parameters bound to `args` as the engine binds them, by position, then by
    /// name, then by default, and its body run: its values, and the final value of each
    /// `mut` parameter an argument was passed to, with that argument's place in `args`.
    fn run_body(&mut self, proc: ProcAt<'p>, args: Vec<(Option<&'p str>, Value)>) -> Flow<Ran> {
        let mut positional = Vec::new();
        let mut named = HashMap::new();
        for (at, (name, value)) in args.into_iter().enumerate() {
            match name {
                Some(name) => {
                    named.insert(name, (at, value));
                }
                None => positional.push((at, value)),
            }
        }
        let mut positional = positional.into_iter();
        let mut frame = Frame::new(proc.file, false, Some(proc.decl));
        // Each `mut` parameter that took an argument, with the argument's place in `args`.
        let mut taken: Vec<(&str, usize)> = Vec::new();
        for param in &proc.proc.params {
            let name = param.name.name.as_str();
            let passed = match param.named_only {
                Some(_) => named.remove(name),
                None => positional.next().or_else(|| named.remove(name)),
            };
            if let (Some(_), Some((at, _))) = (&param.mutable, &passed) {
                taken.push((name, *at));
            }
            let value = match (passed.map(|(_, value)| value), &param.default) {
                (Some(value), _) => value,
                (None, Some(default)) => {
                    let mut frame = Frame::new(proc.file, true, Some(proc.decl));
                    self.run_expr(&mut frame, default)?
                }
                (None, None) => return Err(Stop::Stuck),
            };
            if name != "_" {
                let zero = param
                    .ty
                    .as_ref()
                    .and_then(|ty| self.list_zero(proc.file, ty));
                self.bind(&mut frame, name, value, zero)?;
            }
        }
        // An argument no parameter takes is the checker's.
        if positional.next().is_some() || !named.is_empty() {
            return Err(Stop::Stuck);
        }
        let tail = proc.proc.rets.len() == 1;
        let values = match self.run_block(&mut frame, &proc.proc.body, tail) {
            Ok(value) => value.into_iter().collect(),
            Err(Stop::Return(values)) => values,
            Err(Stop::Break | Stop::Continue) => return Err(Stop::Stuck),
            Err(stop) => return Err(stop),
        };
        for value in &values {
            self.measured(value)?;
        }
        let changed = taken
            .into_iter()
            .filter_map(|(name, at)| Some((at, frame.get(name)?.value.clone())))
            .collect();
        Ok((values, changed))
    }

    /// Runs `block` in a scope of its own: its value when `tail` and it gives one (§7.1).
    fn run_block(
        &mut self,
        frame: &mut Frame<'p>,
        block: &'p Block,
        tail: bool,
    ) -> Flow<Option<Value>> {
        frame.scopes.push(HashMap::new());
        let out = self.run_stmts(frame, &block.stmts, tail);
        frame.scopes.pop();
        out
    }

    /// Runs `stmts` in the current scope: the value of the last when `tail`.
    fn run_stmts(
        &mut self,
        frame: &mut Frame<'p>,
        stmts: &'p [Stmt],
        tail: bool,
    ) -> Flow<Option<Value>> {
        let Some((last, rest)) = stmts.split_last() else {
            return Ok(None);
        };
        for stmt in rest {
            self.run_stmt(frame, stmt)?;
        }
        if tail {
            self.run_tail(frame, last)
        } else {
            self.run_stmt(frame, last).map(|()| None)
        }
    }

    /// Runs `stmt`, the last of a block whose value is used: the value of an expression, of
    /// an `if` that ends in `else`, or of a `match`, as the IR builder lowers it (§7.1).
    fn run_tail(&mut self, frame: &mut Frame<'p>, stmt: &'p Stmt) -> Flow<Option<Value>> {
        let out = self.nest().and_then(|()| {
            let out = match &stmt.kind {
                StmtKind::Expr(value) => self.run_expr(frame, value).map(Some),
                StmtKind::If(stmt) if stmt.ends_in_else() => self.run_if(frame, stmt, true),
                StmtKind::Match(stmt) => self.run_match(frame, stmt, true),
                _ => self.run_stmt_kind(frame, stmt).map(|()| None),
            };
            self.memo.nesting -= 1;
            out
        });
        self.note_failure(frame.file, stmt, &out);
        out
    }

    fn run_stmt(&mut self, frame: &mut Frame<'p>, stmt: &'p Stmt) -> Flow<()> {
        let out = self.nest().and_then(|()| {
            let out = self.run_stmt_kind(frame, stmt);
            self.memo.nesting -= 1;
            out
        });
        self.note_failure(frame.file, stmt, &out);
        out
    }

    /// Records `stmt`, of `file`, as where a test failed when `out` is a stop that fails it
    /// and no statement inside `stmt` was recorded first: the innermost one stands (§3.8).
    fn note_failure<T>(&mut self, file: FileId, stmt: &Stmt, out: &Flow<T>) {
        let failed = matches!(out, Err(stop) if stop.fails());
        if failed && self.memo.failed_at.is_none() {
            self.memo.failed_at = Some((file, stmt.span));
        }
    }

    fn run_stmt_kind(&mut self, frame: &mut Frame<'p>, stmt: &'p Stmt) -> Flow<()> {
        match &stmt.kind {
            StmtKind::Let {
                name, ty, value, ..
            } => {
                let zero = match ty {
                    Some(ty) => self.list_zero(frame.file, ty),
                    None => self.sum_zero(frame.file, Some(frame), value, 0),
                };
                // A `json.decode` in the value reads its text as the type the local is
                // declared with (§14.10).
                if let Some(ty) = ty {
                    self.note_reads_into(frame, value, ty, true);
                }
                let value = self.run_expr(frame, value)?;
                self.bind(frame, &name.name, value, zero)
            }
            StmtKind::LetMany { names, value } => {
                let values = self.run_values(frame, value)?;
                if values.len() != names.len() {
                    return Err(Stop::Stuck);
                }
                for (bound, value) in names.iter().zip(values) {
                    if bound.name.name != "_" {
                        self.bind(frame, &bound.name.name, value, None)?;
                    }
                }
                Ok(())
            }
            StmtKind::Assign { target, op, value } => {
                // An `<op>=` is an error the checker reports, so no program that checked
                // clean holds one.
                if *op != AssignOp::Set {
                    return Err(Stop::Stuck);
                }
                if target.is_discard() {
                    return self.run_expr(frame, value).map(drop);
                }
                let (root, path) = self.run_place(frame, target)?;
                let value = self.run_expr(frame, value)?;
                self.assign(frame, root, &path, value)
            }
            // The targets' indexes first, then the value, as a single assignment.
            StmtKind::AssignMany { targets, value } => {
                let mut places = Vec::with_capacity(targets.len());
                for target in targets {
                    places.push(if target.is_discard() {
                        None
                    } else {
                        Some(self.run_place(frame, target)?)
                    });
                }
                let values = self.run_values(frame, value)?;
                if values.len() != places.len() {
                    return Err(Stop::Stuck);
                }
                for (place, value) in places.into_iter().zip(values) {
                    if let Some((root, path)) = place {
                        self.assign(frame, root, &path, value)?;
                    }
                }
                Ok(())
            }
            StmtKind::If(stmt) => self.run_if(frame, stmt, false).map(drop),
            StmtKind::Match(stmt) => self.run_match(frame, stmt, false).map(drop),
            StmtKind::For(stmt) => self.run_for(frame, stmt),
            StmtKind::Return(values) => {
                let mut out = Vec::with_capacity(values.len());
                for value in values {
                    out.push(self.run_expr(frame, value)?);
                }
                Err(Stop::Return(out))
            }
            StmtKind::Break => Err(Stop::Break),
            StmtKind::Continue => Err(Stop::Continue),
            StmtKind::Block(block) => self.run_block(frame, block, false).map(drop),
            // A call on its own drops its values (§7.9).
            StmtKind::Expr(value) => self.run_values(frame, value).map(drop),
            // The scan refused each of these before the proc ran.
            StmtKind::Parallel { .. } | StmtKind::With { .. } | StmtKind::Jailed { .. } => {
                Err(Stop::Stuck)
            }
            // A `$` line is answered by a faked test's fakes (§19.6); no other proc runs one.
            StmtKind::Shell(line) => self.dollar_statement(frame, line),
            StmtKind::Decl(_) => Err(Stop::Stuck),
        }
    }

    /// `if … else …`, the value of the block that runs when `tail` (§7.4).
    fn run_if(
        &mut self,
        frame: &mut Frame<'p>,
        stmt: &'p IfStmt,
        tail: bool,
    ) -> Flow<Option<Value>> {
        let holds = if let Some(pattern) = &stmt.pattern {
            // A pattern head: the block runs, in a scope holding what the pattern binds,
            // when it takes the value (§4.5).
            let value = self.run_expr(frame, &stmt.cond)?;
            match self.takes(frame, pattern, &value)? {
                Some(bound) => {
                    frame.scopes.push(HashMap::new());
                    let out = (|| {
                        for (name, value) in bound {
                            self.bind(frame, name, value, None)?;
                        }
                        self.run_stmts(frame, &stmt.then.stmts, tail)
                    })();
                    frame.scopes.pop();
                    return out;
                }
                None => false,
            }
        } else {
            let Value::Bool(holds) = self.run_expr(frame, &stmt.cond)? else {
                return Err(Stop::Stuck);
            };
            holds
        };
        if holds {
            return self.run_block(frame, &stmt.then, tail);
        }
        match &stmt.else_ {
            Some(Else::If(next)) => self.run_if(frame, next, tail),
            Some(Else::Block(block)) => self.run_block(frame, block, tail),
            None => Ok(None),
        }
    }

    /// `match` (§7.12): the first arm whose pattern takes the value and whose guard, if it
    /// has one, holds runs, in a scope of its own holding what the pattern binds; its value
    /// when `tail`.
    fn run_match(
        &mut self,
        frame: &mut Frame<'p>,
        stmt: &'p MatchStmt,
        tail: bool,
    ) -> Flow<Option<Value>> {
        let value = self.run_expr(frame, &stmt.value)?;
        for (index, arm) in stmt.arms.iter().enumerate() {
            // The last arm's bare word that names no member takes the value whole.
            let bound = if let Some(word) = self.whole_word(frame.file, stmt, index) {
                vec![(word.name.as_str(), value.clone())]
            } else if let Some(bound) = self.takes(frame, &arm.pattern, &value)? {
                bound
            } else {
                continue;
            };
            frame.scopes.push(HashMap::new());
            // `None` when the arm's guard does not hold: the next arm is tried.
            let out = (|| {
                for (name, value) in bound {
                    self.bind(frame, name, value, None)?;
                }
                if let Some(guard) = &arm.guard {
                    let Value::Bool(holds) = self.run_expr(frame, guard)? else {
                        return Err(Stop::Stuck);
                    };
                    if !holds {
                        return Ok(None);
                    }
                }
                match &arm.body.kind {
                    StmtKind::Block(block) => self.run_stmts(frame, &block.stmts, tail),
                    _ if tail => self.run_tail(frame, &arm.body),
                    _ => self.run_stmt(frame, &arm.body).map(|()| None),
                }
                .map(Some)
            })();
            frame.scopes.pop();
            if let Some(done) = out? {
                return Ok(done);
            }
        }
        // A value no arm takes is the checker's.
        Err(Stop::Stuck)
    }

    /// What `pattern` binds when it takes `value`, as the engine matches (§7.12): the
    /// member, and each literal place equal to what the member carries there, by `==`;
    /// `None` when it does not take it.
    fn takes(
        &mut self,
        frame: &mut Frame<'p>,
        pattern: &'p Pattern,
        value: &Value,
    ) -> Flow<Option<Vec<(&'p str, Value)>>> {
        let Some(places) = matched(pattern, value) else {
            return Ok(None);
        };
        let mut bound = Vec::new();
        for (place, carried) in places {
            match &place.kind {
                PlaceKind::Bind(name) => bound.push((name.name.as_str(), carried.clone())),
                PlaceKind::Skip => {}
                PlaceKind::Literal(literal) => {
                    let literal = self.run_expr(frame, literal)?;
                    let equal = apply_binary(BinaryOp::Eq, carried.clone(), literal);
                    if equal != Ok(Some(Value::Bool(true))) {
                        return Ok(None);
                    }
                }
            }
        }
        Ok(Some(bound))
    }

    /// `for` (§7.5): the collection or the range's bounds evaluated once, then the body run
    /// once a step, with fresh loop variables.
    fn run_for(&mut self, frame: &mut Frame<'p>, stmt: &'p ForStmt) -> Flow<()> {
        match &stmt.head.iter {
            ForIter::Range { lo, hi } => {
                let (Value::Int(lo), Value::Int(hi)) =
                    (self.run_expr(frame, lo)?, self.run_expr(frame, hi)?)
                else {
                    return Err(Stop::Stuck);
                };
                for i in lo..hi {
                    let index = Value::Int(i.saturating_sub(lo));
                    if !self.run_iteration(frame, stmt, index, Value::Int(i))? {
                        break;
                    }
                }
            }
            ForIter::Expr(iter) => {
                let pairs: Vec<(Value, Value)> = match self.run_expr(frame, iter)? {
                    Value::List(items) => items
                        .into_iter()
                        .enumerate()
                        .map(|(i, item)| (Value::Int(i64::try_from(i).unwrap_or(i64::MAX)), item))
                        .collect(),
                    Value::Map(entries) => entries
                        .into_iter()
                        .map(|(key, value)| (Value::Str(key), value))
                        .collect(),
                    _ => return Err(Stop::Stuck),
                };
                for (key, value) in pairs {
                    if !self.run_iteration(frame, stmt, key, value)? {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// One step of `stmt`: its loop variables bound to `key` and `value`, or to `value`
    /// alone, and its body run. False once a `break` ends the loop.
    fn run_iteration(
        &mut self,
        frame: &mut Frame<'p>,
        stmt: &'p ForStmt,
        key: Value,
        value: Value,
    ) -> Flow<bool> {
        self.tick(1)?;
        let bound = match stmt.head.binds.len() {
            1 => vec![value],
            _ => vec![key, value],
        };
        frame.scopes.push(HashMap::new());
        let out = (|| {
            for (bind, value) in stmt.head.binds.iter().zip(bound) {
                if bind.name != "_" {
                    self.bind(frame, &bind.name, value, None)?;
                }
            }
            self.run_stmts(frame, &stmt.body.stmts, false)
        })();
        frame.scopes.pop();
        match out {
            Ok(_) | Err(Stop::Continue) => Ok(true),
            Err(Stop::Break) => Ok(false),
            Err(stop) => Err(stop),
        }
    }

    /// The local an assignment's `target` names, and the keys and indexes after it, each
    /// evaluated, from the root out.
    fn run_place(&mut self, frame: &mut Frame<'p>, target: &'p Expr) -> Flow<(&'p str, Vec<Step>)> {
        match &target.kind {
            ExprKind::Name(name) => Ok((name, Vec::new())),
            ExprKind::Paren(inner) => self.run_place(frame, inner),
            ExprKind::Field { base, member } => {
                let (root, mut path) = self.run_place(frame, base)?;
                path.push(Step::Key(member_key(member)));
                Ok((root, path))
            }
            ExprKind::Index { base, index } => {
                let (root, mut path) = self.run_place(frame, base)?;
                path.push(match self.run_expr(frame, index)? {
                    Value::Int(at) => Step::Index(at),
                    Value::Str(key) => Step::Key(key),
                    _ => return Err(Stop::Stuck),
                });
                Ok((root, path))
            }
            _ => Err(Stop::Stuck),
        }
    }

    /// A copy of the value at `root` and `path` in `frame`, as the engine reads a `mut`
    /// argument's place (§6.6): a key the map lacks and an index out of range fail the
    /// proc, as a write to them does.
    fn read_place(frame: &Frame<'p>, root: &str, path: &[Step]) -> Flow<Value> {
        let mut value = &frame.get(root).ok_or(Stop::Stuck)?.value;
        for step in path {
            value = match (step, value) {
                (Step::Key(key), Value::Map(entries)) => entries
                    .get(key)
                    .ok_or_else(|| Stop::Fail(format!("no key {}", Value::Str(key.clone()))))?,
                (Step::Key(key), Value::Struct { fields, .. }) => {
                    fields.get(key).ok_or(Stop::Stuck)?
                }
                (Step::Index(at), Value::List(items)) => usize::try_from(*at)
                    .ok()
                    .and_then(|i| items.get(i))
                    .ok_or_else(|| Stop::Fail(out_of_range(*at, items.len())))?,
                _ => return Err(Stop::Stuck),
            };
        }
        Ok(value.clone())
    }

    /// `root` and `path` `=` `value` (§4.4), as the engine assigns: it sets a map's key
    /// whether it is there or not, and the local is measured again.
    fn assign(
        &mut self,
        frame: &mut Frame<'p>,
        root: &str,
        path: &[Step],
        value: Value,
    ) -> Flow<()> {
        // A constant, or a name that is no local, is the checker's.
        let local = frame.get_mut(root).ok_or(Stop::Stuck)?;
        let mut slot = &mut local.value;
        for (i, step) in path.iter().enumerate() {
            let last = i + 1 == path.len();
            slot = match (step, slot) {
                (Step::Key(key), Value::Map(entries)) => {
                    if last && !entries.contains_key(key) {
                        entries.insert(key.clone(), Value::Nil);
                    }
                    entries
                        .get_mut(key)
                        .ok_or_else(|| Stop::Fail(format!("no key {}", Value::Str(key.clone()))))?
                }
                (Step::Key(key), Value::Struct { fields, .. }) => {
                    fields.get_mut(key).ok_or(Stop::Stuck)?
                }
                (Step::Index(at), Value::List(items)) => {
                    let len = items.len();
                    usize::try_from(*at)
                        .ok()
                        .and_then(|i| items.get_mut(i))
                        .ok_or_else(|| Stop::Fail(out_of_range(*at, len)))?
                }
                _ => return Err(Stop::Stuck),
            };
        }
        *slot = value;
        let local = frame.get_mut(root).ok_or(Stop::Stuck)?;
        local.size = self.measured(&local.value)?;
        Ok(())
    }

    /// `expr`'s values: a call's, or the one value of any other expression.
    fn run_values(&mut self, frame: &mut Frame<'p>, expr: &'p Expr) -> Flow<Vec<Value>> {
        match &expr.kind {
            ExprKind::Call { callee, args } => {
                self.nest()?;
                let out = self.run_call(frame, expr.span, callee, args);
                self.memo.nesting -= 1;
                out
            }
            _ => Ok(vec![self.run_expr(frame, expr)?]),
        }
    }

    fn run_expr(&mut self, frame: &mut Frame<'p>, expr: &'p Expr) -> Flow<Value> {
        self.nest()?;
        let out = self.run_expr_kind(frame, expr);
        self.memo.nesting -= 1;
        out
    }

    fn run_expr_kind(&mut self, frame: &mut Frame<'p>, expr: &'p Expr) -> Flow<Value> {
        match &expr.kind {
            ExprKind::Int(value) => Ok(Value::Int(*value)),
            ExprKind::Float(value) => Ok(Value::Float(*value)),
            ExprKind::Duration { value, unit } => Ok(Value::Duration(unit.literal_millis(*value))),
            ExprKind::Str(lit) => {
                let mut text = String::new();
                for part in &lit.parts {
                    match part {
                        StrPart::Text(part) => text.push_str(part),
                        StrPart::Interp(inner) => {
                            let value = self.run_expr(frame, inner)?;
                            text.push_str(&value.interp_text().ok_or(Stop::Stuck)?);
                        }
                    }
                }
                Ok(Value::Str(text))
            }
            ExprKind::Bool(value) => Ok(Value::Bool(*value)),
            ExprKind::Nil => Ok(Value::Nil),
            ExprKind::Name(name) => self.run_name(frame, expr.span, name),
            ExprKind::List(items) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    values.push(self.run_expr(frame, item)?);
                }
                Ok(Value::List(values))
            }
            ExprKind::Map(entries) => {
                let mut pairs = Vec::with_capacity(entries.len());
                for entry in entries {
                    pairs.push((entry.key.name.clone(), self.run_expr(frame, &entry.value)?));
                }
                Ok(Value::Map(Entries::first_wins(pairs)))
            }
            ExprKind::StructLit {
                name,
                types,
                fields,
            } => self.run_struct(frame, name, types, fields),
            ExprKind::Paren(inner) => self.run_expr(frame, inner),
            ExprKind::Unary { op, operand } => {
                let value = self.run_expr(frame, operand)?;
                op_value(apply_unary(*op, value))
            }
            // The right side runs only when the left leaves the outcome open (§6.1).
            ExprKind::Binary {
                op: op @ (BinaryOp::And | BinaryOp::Or),
                lhs,
                rhs,
                ..
            } => {
                let Value::Bool(left) = self.run_expr(frame, lhs)? else {
                    return Err(Stop::Stuck);
                };
                if left == (*op == BinaryOp::Or) {
                    return Ok(Value::Bool(left));
                }
                match self.run_expr(frame, rhs)? {
                    right @ Value::Bool(_) => Ok(right),
                    _ => Err(Stop::Stuck),
                }
            }
            // `nil` takes the right side, which runs only then (§6.4).
            ExprKind::Binary {
                op: BinaryOp::Coalesce,
                lhs,
                rhs,
                ..
            } => match self.run_expr(frame, lhs)? {
                Value::Nil => self.run_expr(frame, rhs),
                left => Ok(left),
            },
            ExprKind::Binary { op, lhs, rhs, .. } => {
                let left = self.run_expr(frame, lhs)?;
                let right = self.run_expr(frame, rhs)?;
                op_value(apply_binary(*op, left, right))
            }
            ExprKind::Field { .. } => self.run_chain(frame, expr),
            ExprKind::Index { base, index } => {
                let base = self.run_expr(frame, base)?;
                let index = self.run_expr(frame, index)?;
                match (base, index) {
                    // An index out of range is `nil`, as a missing key is (§3.6).
                    (Value::List(mut items), Value::Int(at)) => Ok(usize::try_from(at)
                        .ok()
                        .filter(|&i| i < items.len())
                        .map_or(Value::Nil, |i| items.swap_remove(i))),
                    // A missing key is `nil` (§5.7).
                    (Value::Map(mut entries), Value::Str(key)) => {
                        Ok(entries.remove(&key).unwrap_or(Value::Nil))
                    }
                    _ => Err(Stop::Stuck),
                }
            }
            ExprKind::Call { callee, args } => {
                let mut values = self.run_call(frame, expr.span, callee, args)?;
                match values.len() {
                    1 => values.pop().ok_or(Stop::Stuck),
                    _ => Err(Stop::Stuck),
                }
            }
            ExprKind::If(stmt) => self.run_if(frame, stmt, true)?.ok_or(Stop::Stuck),
            ExprKind::Match(stmt) => self.run_match(frame, stmt, true)?.ok_or(Stop::Stuck),
            // `self` is the checker's, and the scan refused the rest.
            ExprKind::Shell(line) => self.dollar_value(frame, line),
            ExprKind::SelfRef
            | ExprKind::Ask(_)
            | ExprKind::With(_)
            | ExprKind::Jailed(_)
            | ExprKind::Parallel(_)
            | ExprKind::Proc(_)
            | ExprKind::Type(_)
            | ExprKind::Types(_)
            | ExprKind::Error => Err(Stop::Stuck),
        }
    }

    /// The value `name`, read at `span`, reads: a local's, then a constant's, a struct
    /// constant's or a proc's; a word that names nothing, or only a type, and is spelled as a
    /// member is that member's word, and one that names a value and a member is an error
    /// (§5.2).
    fn run_name(&mut self, frame: &Frame<'p>, span: Span, name: &str) -> Flow<Value> {
        if let Some(local) = frame.get(name) {
            self.pay(local.size)?;
            return Ok(local.value.clone());
        }
        if self.unbound_member_word(frame.file, name) {
            return Ok(Value::Str(name.to_owned()));
        }
        if self.names_value_and_member(frame.file, span, name) {
            return Err(Stop::Stuck);
        }
        match self.lookup(frame.file, name) {
            Some(Target::Decl { pkg, decl }) => self.run_decl(frame.file, pkg, decl),
            _ => Err(Stop::Stuck),
        }
    }

    /// The value of top-level `decl` of `pkg`, read in `file`: a constant's or a struct
    /// constant's, read as a constant reads it and paid for, or a proc as a value.
    fn run_decl(&mut self, file: FileId, pkg: &'p str, decl: &'p ast::Decl) -> Flow<Value> {
        match &decl.value {
            DeclValue::Const(_) | DeclValue::StructBody(_) => {
                let node = self.const_node(file, pkg, decl).ok_or(Stop::Stuck)?;
                // One being evaluated is on a cycle, which evaluating the deps of the
                // constant that called the proc reported.
                if matches!(self.memo.states.get(&node), Some(State::Forcing)) {
                    return Err(Stop::Stuck);
                }
                let value = self.read(node).ok_or(Stop::Stuck)?;
                if let Some(State::Done(Some((_, size)))) = self.memo.states.get(&node) {
                    let size = *size;
                    self.pay(size)?;
                }
                Ok(value)
            }
            DeclValue::Proc(proc) => {
                let proc = ProcAt {
                    pkg,
                    file,
                    decl,
                    proc,
                };
                Ok(Value::Proc(ProcRef::Named(self.proc_identity(proc))))
            }
            _ => Err(Stop::Stuck),
        }
    }

    /// A field chain, `a.b.c` (§6.5): a package's member, an enum's member, or a field or
    /// key of a value; a missing key of a map is `nil` (§5.7).
    fn run_chain(&mut self, frame: &mut Frame<'p>, expr: &'p Expr) -> Flow<Value> {
        let (root, members) = flatten(expr);
        let first = members[0].0;
        let (mut value, used) = match &root.kind {
            ExprKind::Name(name) if frame.get(name).is_none() => {
                // An alias of an enum names its members as the enum does (§5.12).
                match self.enum_target(frame.file, self.lookup(frame.file, name)) {
                    Some(Target::Package(pkg)) => {
                        let top = self.tables[pkg].get(member_key(first).as_str());
                        let decl = top.ok_or(Stop::Stuck)?.decl;
                        let end = self.enum_of(frame.file, pkg, decl).1;
                        match &end.value {
                            DeclValue::Enum(_) if members.len() > 1 => {
                                (enum_member(end, members[1].0).ok_or(Stop::Stuck)?, 2)
                            }
                            // An alias of a plugin's enum, `shared.Prio.Urgent` (§16.3).
                            _ if members.len() > 1
                                && self.plugin_enum_alias(frame.file, pkg, decl).is_some() =>
                            {
                                let read =
                                    self.plugin_alias_member(frame.file, pkg, decl, members[1].0);
                                (read.ok_or(Stop::Stuck)?, 2)
                            }
                            _ => (self.run_decl(frame.file, pkg, decl)?, 1),
                        }
                    }
                    Some(Target::Std(ns)) if members.len() > 1 => {
                        let member = std_enum_member(ns, first, members[1].0, self.program.agents);
                        (member.ok_or(Stop::Stuck)?, 2)
                    }
                    // A member of an enum the plugin declares, whose value is its name (§16.3).
                    Some(Target::Plugin) if members.len() > 1 => {
                        let e = self
                            .plugin_schema(frame.file, name)
                            .and_then(|schema| schema.enums.get(&member_key(first)))
                            .ok_or(Stop::Stuck)?;
                        let value = member_key(members[1].0);
                        if !e.has(&value) {
                            return Err(Stop::Stuck);
                        }
                        (Value::Str(value), 2)
                    }
                    Some(Target::Decl { decl, .. }) if matches!(decl.value, DeclValue::Enum(_)) => {
                        (enum_member(decl, first).ok_or(Stop::Stuck)?, 1)
                    }
                    // An alias of a plugin's enum, `Prio.Urgent` (§16.3).
                    Some(Target::Decl { pkg, decl })
                        if self.plugin_enum_alias(frame.file, pkg, decl).is_some() =>
                    {
                        let read = self.plugin_alias_member(frame.file, pkg, decl, first);
                        (read.ok_or(Stop::Stuck)?, 1)
                    }
                    Some(Target::Decl { pkg, decl }) => (self.run_decl(frame.file, pkg, decl)?, 0),
                    _ => return Err(Stop::Stuck),
                }
            }
            _ => (self.run_expr(frame, root)?, 0),
        };
        for &(member, _) in members.iter().skip(used) {
            let key = member_key(member);
            value = match value {
                Value::Map(mut entries) => entries.remove(&key).unwrap_or(Value::Nil),
                // A std error's field (§5.4) is read as a struct's.
                Value::Struct { mut fields, .. } | Value::Error(mut fields) => {
                    fields.remove(&key).ok_or(Stop::Stuck)?
                }
                _ => return Err(Stop::Stuck),
            };
        }
        Ok(value)
    }

    /// A struct literal `name{ fields }` (§5.8), every field of its type written once or
    /// left out for its default or `nil` (§2.5), or of a plugin's struct, each field it
    /// leaves out its default (§16.3).
    fn run_struct(
        &mut self,
        frame: &mut Frame<'p>,
        name: &QName,
        types: &'p [ast::Type],
        fields: &'p [FieldInit],
    ) -> Flow<Value> {
        if let Some(of) = self.plugin_struct(frame.file, name) {
            let mut written = Vec::with_capacity(fields.len());
            for field in fields {
                written.push((field.name.name.clone(), self.run_expr(frame, &field.value)?));
            }
            let count = written.len();
            let written = Entries::first_wins(written);
            if written.len() != count {
                return Err(Stop::Stuck);
            }
            return of.filled(written).ok_or(Stop::Stuck);
        }
        let (pkg, decl) = self
            .decl_named(frame.file, name)
            .and_then(|(pkg, decl)| self.literal_end(frame.file, pkg, decl, types))
            .ok_or(Stop::Stuck)?;
        let DeclValue::Struct(declared) = &decl.value else {
            return Err(Stop::Stuck);
        };
        let mut written = Vec::with_capacity(fields.len());
        for field in fields {
            written.push((field.name.name.clone(), self.run_expr(frame, &field.value)?));
        }
        let known = |field: &FieldInit| {
            declared
                .fields
                .iter()
                .any(|d| d.name.name == field.name.name)
        };
        if !fields.iter().all(known) {
            return Err(Stop::Stuck);
        }
        // A field left out holds its default, or `nil` for a `T?` (§2.5).
        for (index, field) in declared.fields.iter().enumerate() {
            if written.iter().any(|(name, _)| *name == field.name.name) {
                continue;
            }
            let value = self
                .left_out(frame.file, pkg, decl, index)
                .ok_or(Stop::Stuck)?;
            written.push((field.name.name.clone(), value));
        }
        let count = written.len();
        let out = Entries::first_wins(written);
        if out.len() != count || out.len() != declared.fields.len() {
            return Err(Stop::Stuck);
        }
        Ok(Value::Struct {
            name: identity(pkg, &decl.name.name),
            fields: out,
        })
    }

    /// The values `callee(args)`, the call at `at`, gives in `frame`.
    fn run_call(
        &mut self,
        frame: &mut Frame<'p>,
        at: Span,
        callee: &'p Expr,
        args: &'p [Arg],
    ) -> Flow<Vec<Value>> {
        let found = self.callee(frame.file, &|name| frame.get(name).is_some(), callee);
        // A parameter's default calls nothing but procs and the std functions that run at
        // load, `fn.partial` among them (§6.2), which the checker reports.
        let at_load = match found {
            Callee::Builtin(name) => name == "partial",
            Callee::Member(_) | Callee::Proc(_) | Callee::Std(_) => true,
            Callee::NotAtLoad(..)
            | Callee::Fake(_)
            | Callee::Effect(_)
            | Callee::Http(..)
            | Callee::Fs(..)
            | Callee::Reaches(_)
            | Callee::Open => false,
        };
        if frame.default && !at_load {
            return Err(Stop::Stuck);
        }
        let value = match found {
            Callee::Member(name) => {
                let mut values = Vec::with_capacity(args.len());
                for arg in args {
                    values.push(self.run_expr(frame, &arg.value)?);
                }
                // `Ok()` is a result that gives nothing, which carries `nil`.
                if name == parser::OK_MEMBER && values.is_empty() {
                    values.push(Value::Nil);
                }
                Value::Member { name, values }
            }
            Callee::Builtin("fail") => {
                let mut passed = Vec::with_capacity(args.len());
                for arg in args {
                    let name = arg.name.as_ref().map(|name| name.name.as_str());
                    passed.push((name, self.run_expr(frame, &arg.value)?));
                }
                self.std_call(None, "fail", passed)?
            }
            Callee::Builtin("inspect") => {
                self.run_inspect(frame, at, args)?;
                return Ok(Vec::new());
            }
            // A faked test's fakes: one is set, and a call it answers runs nothing (§19.6).
            Callee::Fake(f) if matches!(f.name, "fake_sh" | "fake_http" | "fake_fs") => {
                self.run_fake(frame, &f, args)?;
                return Ok(Vec::new());
            }
            Callee::Effect(name) => {
                let text = self.effect_text(frame, name, args)?;
                self.answer(&text)?
            }
            Callee::Http(f, _) => {
                let url = self.http_url(frame, &f, args)?;
                self.http_answer(&url)?
            }
            Callee::Fs(f, _) => self.fs_answer(frame, &f, args)?,
            Callee::Builtin("partial") => {
                let (first, rest) = args.split_first().ok_or(Stop::Stuck)?;
                let mut passed = vec![(
                    None,
                    Value::Proc(self.run_partial_proc(frame, &first.value)?),
                )];
                for arg in rest {
                    let name = arg.name.as_ref().ok_or(Stop::Stuck)?;
                    passed.push((Some(name.name.as_str()), self.run_expr(frame, &arg.value)?));
                }
                self.std_call(Some("fn"), "partial", passed)?
            }
            Callee::Std(f) if f.takes_a_type() => self.run_decode(frame, callee, args)?,
            Callee::Std(f) => {
                let mut passed = Vec::with_capacity(args.len());
                for arg in args {
                    let name = arg.name.as_ref().map(|name| name.name.as_str());
                    let value = self.run_expr(frame, &arg.value)?;
                    self.measured(&value)?;
                    passed.push((name, value));
                }
                if f.ns == Some("math") && f.name == "sum" {
                    self.sum_args(frame.file, Some(frame), args, &mut passed)?;
                }
                let value = if f.calls_its_proc() {
                    // The scan refused a proc argument that names no proc.
                    let is_local = |name: &str| frame.get(name).is_some();
                    let procs = self.higher_procs(frame.file, &is_local, &f, args);
                    let procs = procs.map_err(|_| Stop::Stuck)?;
                    self.higher_call(&f, &procs, passed)?
                } else {
                    self.std_call(f.ns, f.name, passed)?
                };
                self.measured(&value)?;
                value
            }
            Callee::Proc(proc) => {
                let mut passed = Vec::with_capacity(args.len());
                // The place each `mut` argument passes, resolved once, here (§6.6).
                let mut places = Vec::with_capacity(args.len());
                for arg in args {
                    let name = arg.name.as_ref().map(|name| name.name.as_str());
                    if arg.mutable.is_some() {
                        let (root, path) = self.run_place(frame, &arg.value)?;
                        passed.push((name, Self::read_place(frame, root, &path)?));
                        places.push(Some((root, path)));
                    } else {
                        passed.push((name, self.run_expr(frame, &arg.value)?));
                        places.push(None);
                    }
                }
                let (values, changed) = self.run_proc_changing(proc, passed)?;
                // A call that stops writes nothing back, as the run it stands for fails.
                for (at, value) in changed {
                    if let Some((root, path)) = &places[at] {
                        self.assign(frame, root, path, value)?;
                    }
                }
                return Ok(values);
            }
            // The scan refused what reaches past computing before the proc ran.
            Callee::Builtin(_)
            | Callee::NotAtLoad(..)
            | Callee::Fake(_)
            | Callee::Reaches(_)
            | Callee::Open => return Err(Stop::Stuck),
        };
        Ok(vec![value])
    }

    /// The result of the `json.decode` `callee(args)` calls in `frame` (§14.10), reading its
    /// text as the type in the callee's brackets or, with none, as the declared type of the
    /// local it goes to. A type that names a type parameter of the proc running is not known at
    /// load ([`Stop::TypeParameter`]), and a decode with no type is the checker's.
    fn run_decode(
        &mut self,
        frame: &mut Frame<'p>,
        callee: &'p Expr,
        args: &'p [Arg],
    ) -> Flow<Value> {
        let is_local = |name: &str| frame.get(name).is_some();
        let brackets = self.type_brackets(frame.file, &is_local, callee);
        let owned;
        let ty: &ast::Type = match brackets {
            Some((_, index)) => {
                owned = parser::expr_type(index).ok_or(Stop::Stuck)?;
                &owned
            }
            None => frame
                .reads_into
                .get(&callee.span)
                .copied()
                .ok_or(Stop::Stuck)?,
        };
        if let Some(decl) = frame.decl {
            let named = decl
                .type_params()
                .iter()
                .find(|param| names_type_parameter(ty, &param.name));
            if let Some(param) = named {
                let base = brackets.map_or(callee, |(base, _)| base);
                let proc = self
                    .main_identity(decl)
                    .unwrap_or_else(|| identity(self.file_pkg[&frame.file], &decl.name.name));
                return Err(Stop::TypeParameter {
                    decode: self.text(frame.file, base.span).to_owned(),
                    param: param.name.clone(),
                    proc,
                });
            }
        }
        let mut passed = Vec::with_capacity(args.len());
        for arg in args {
            let name = arg.name.as_ref().map(|name| name.name.as_str());
            let value = self.run_expr(frame, &arg.value)?;
            self.measured(&value)?;
            passed.push((name, value));
        }
        let value = match self.decode_at_load(frame.file, callee.span, ty, passed) {
            Some(Ok(value)) => value,
            Some(Err(reason)) => return Err(Stop::Fail(reason)),
            None => return Err(Stop::Stuck),
        };
        self.measured(&value)?;
        Ok(value)
    }

    /// Records `declared`, the type of the local `value` is written for, as the type of each
    /// call in `value` that takes a type it is not given in brackets, by its callee's span, as
    /// the checker does (§14.10): such a call is an operand of the `??` chain `value` is, the
    /// last aside, parentheses stripped, however the chain nests. `last` is whether `value`
    /// ends the chain.
    fn note_reads_into(
        &self,
        frame: &mut Frame<'p>,
        value: &'p Expr,
        declared: &'p ast::Type,
        last: bool,
    ) {
        let value = strip_parens(value);
        match &value.kind {
            ExprKind::Binary {
                op: BinaryOp::Coalesce,
                lhs,
                rhs,
                ..
            } => {
                self.note_reads_into(frame, lhs, declared, false);
                self.note_reads_into(frame, rhs, declared, last);
            }
            // `ok(json.decode(text))` reads the declared type through the `ok`.
            ExprKind::Call { callee, args, .. }
                if args.len() == 1
                    && matches!(
                        self.callee(frame.file, &|name| frame.get(name).is_some(), callee),
                        Callee::Std(f) if f.ns.is_none() && f.name == "ok"
                    ) =>
            {
                self.note_reads_into(frame, &args[0].value, declared, false);
            }
            ExprKind::Call { callee, .. }
                if !last
                    && !matches!(callee.kind, ExprKind::Index { .. })
                    && matches!(
                        self.callee(frame.file, &|name| frame.get(name).is_some(), callee),
                        Callee::Std(f) if f.takes_a_type()
                    ) =>
            {
                frame.reads_into.insert(callee.span, declared);
            }
            _ => {}
        }
    }

    /// `inspect(x, want=…)`, the call at `at` (§3.8): writes `x` as source, on one line, and
    /// fails the test unless that is `want`, or when it has none. Under [`Tests::Update`] it
    /// records what it wrote where `want` is missing or differs, and fails only a call it
    /// reached before in the test that wrote something else. Only a test runs it.
    fn run_inspect(&mut self, frame: &mut Frame<'p>, at: Span, args: &'p [Arg]) -> Flow<()> {
        if self.in_test.is_none() {
            return Err(Stop::Stuck);
        }
        let (mut value, mut want) = (None, None);
        for arg in args {
            match arg.name.as_ref().map(|name| name.name.as_str()) {
                Some("want") if want.is_none() => want = Some(arg),
                Some("x") | None if value.is_none() => value = Some(arg),
                // Arguments that do not bind are the checker's.
                _ => return Err(Stop::Stuck),
            }
        }
        let value = value.ok_or(Stop::Stuck)?;
        let value = self.run_expr(frame, &value.value)?;
        self.measured(&value)?;
        let wanted = match want {
            None => None,
            Some(arg) => match self.run_expr(frame, &arg.value)? {
                Value::Str(text) => Some(text),
                Value::Nil => None,
                _ => return Err(Stop::Stuck),
            },
        };
        let text = self.inspect_text(&value, (frame.file, at));
        if matches!(self.opts.tests, Tests::Update(_)) {
            let site = (frame.file, at);
            if let Some(first) = self.reached.get(&site) {
                return if *first == text {
                    Ok(())
                } else {
                    Err(Stop::Fail(format!("inspect got {text}, want {first}")))
                };
            }
            self.reached.insert(site, text.clone());
            if wanted.as_deref() != Some(text.as_str()) {
                self.snapshots.push(Snapshot {
                    file: frame.file,
                    call: at,
                    want: want.map(|arg| arg.value.span),
                    text,
                });
            }
            return Ok(());
        }
        match wanted {
            Some(want) if want == text => Ok(()),
            Some(want) => Err(Stop::Fail(format!("inspect got {text}, want {want}"))),
            None => Err(Stop::Fail(
                "inspect has no want yet, run afk test --update".to_owned(),
            )),
        }
    }

    /// What std function `name` of `ns` gives for `passed`, through its twin: a fault stops
    /// the proc with its reason, and arguments the checker rules out stop it silently.
    fn std_call(
        &self,
        ns: Option<&str>,
        name: &str,
        passed: Vec<(Option<&str>, Value)>,
    ) -> Flow<Value> {
        match self.twin(ns, name, passed) {
            Some(Ok(value)) => Ok(value),
            Some(Err(reason)) => Err(Stop::Fail(reason)),
            None => Err(Stop::Stuck),
        }
    }

    /// The top-level proc `expr`, `fn.partial`'s first argument in `frame`, names directly, by
    /// its identity (§8.6); anything else is the checker's.
    fn run_partial_proc(&self, frame: &Frame<'p>, expr: &'p Expr) -> Flow<ProcRef> {
        let (root, members) = flatten(expr.unparen());
        let ExprKind::Name(name) = &root.kind else {
            return Err(Stop::Stuck);
        };
        if frame.get(name).is_some() {
            return Err(Stop::Stuck);
        }
        let (pkg, decl) = match (self.lookup(frame.file, name), members.as_slice()) {
            (Some(Target::Decl { pkg, decl }), []) => (pkg, decl),
            (Some(Target::Package(pkg)), [(member, _)]) => {
                let top = self.member_top(frame.file, pkg, &member_key(member));
                (pkg, top.ok_or(Stop::Stuck)?.decl)
            }
            _ => return Err(Stop::Stuck),
        };
        match (&decl.value, self.top_file(pkg, decl)) {
            (DeclValue::Proc(proc), Some(file)) => Ok(ProcRef::Named(self.proc_identity(ProcAt {
                pkg,
                file,
                decl,
                proc,
            }))),
            _ => Err(Stop::Stuck),
        }
    }

    /// Hands `math.sum`, called in `file` with `args` evaluated to `passed`, the zero of its
    /// list's item type, as the IR hands a run's call, read off the type the list is written
    /// with ([`sum_zero`](Self::sum_zero)). A list with items needs none. An empty one with no
    /// written type stops the call: silently when it is an empty list literal, which the
    /// checker reports, and as [`Stop::NoItemType`] otherwise.
    fn sum_args(
        &self,
        file: FileId,
        frame: Option<&Frame<'p>>,
        args: &'p [Arg],
        passed: &mut Vec<(Option<&'p str>, Value)>,
    ) -> Flow<()> {
        // A call with no list is the checker's, and the twin's to refuse.
        let list = args
            .iter()
            .zip(passed.iter())
            .find(|(arg, _)| arg.name.as_ref().is_none_or(|name| name.name == "xs"));
        let Some((arg, (_, value))) = list else {
            return Ok(());
        };
        let empty = matches!(value, Value::List(items) if items.is_empty());
        match self.sum_zero(file, frame, &arg.value, 0) {
            Some(zero) => {
                passed.push((Some("zero"), zero));
                Ok(())
            }
            None if !empty => Ok(()),
            None if matches!(arg.value.unparen().kind, ExprKind::List(_)) => Err(Stop::Stuck),
            None => Err(Stop::NoItemType),
        }
    }

    /// The zero `math.sum` gives `expr`, a list written in `file`, when it is empty: by the
    /// type written where the list is bound, a parameter's or a local's of `frame`, or the one
    /// return type of the top-level proc whose call gives it, followed through untyped locals,
    /// constants and parentheses. `None` where no type is written, or past `depth`
    /// [`MAX_DEPTH`] constants, as on a cycle the resolver reports.
    fn sum_zero(
        &self,
        file: FileId,
        frame: Option<&Frame<'p>>,
        expr: &'p Expr,
        depth: usize,
    ) -> Option<Value> {
        if depth > MAX_DEPTH {
            return None;
        }
        match &expr.kind {
            ExprKind::Paren(inner) => self.sum_zero(file, frame, inner, depth + 1),
            ExprKind::Name(name) => {
                if let Some(local) = frame.and_then(|frame| frame.get(name)) {
                    return local.zero.clone();
                }
                let Some(Target::Decl { pkg, decl }) = self.lookup(file, name) else {
                    return None;
                };
                let DeclValue::Const(value) = &decl.value else {
                    return None;
                };
                // A local constant is declared in the file that names it.
                let at = self.top_file(pkg, decl).unwrap_or(file);
                self.sum_zero(at, None, value, depth + 1)
            }
            ExprKind::Call { callee, .. } => {
                let is_local = |name: &str| frame.is_some_and(|frame| frame.get(name).is_some());
                let Callee::Proc(proc) = self.callee(file, &is_local, callee) else {
                    return None;
                };
                match proc.proc.rets.as_slice() {
                    [ret] => self.list_zero(proc.file, ret),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The zero `math.sum` gives an empty list of type `ty`, written in `file`, as the IR
    /// hands a run's call: `0` for a list of `int`, `0.0` for a list of `float`, either
    /// named through type aliases (§5.12).
    fn list_zero(&self, file: FileId, ty: &'p ast::Type) -> Option<Value> {
        let (file, ty, given) = self.unalias(file, ty, Given::default());
        let TypeKind::List(item) = &ty.kind else {
            return None;
        };
        match self.unalias(file, item, given).1.kind {
            TypeKind::Int => Some(Value::Int(0)),
            TypeKind::Float => Some(Value::Float(Float::from_int(0))),
            _ => None,
        }
    }

    /// The type `ty`, written in `file` where `given` holds the types written for the type
    /// parameters it may name, names, with the file it is written in and the types given
    /// there: the type at the end of the aliases it leads through (§5.12), with or without
    /// types in brackets, a type parameter read as the type written for it, or `ty` itself.
    /// A chain is followed at most [`ALIAS_DEPTH`] steps, so a cycle, which the resolver
    /// reports, ends. `ty` may be of any lifetime the program outlives: a type the parser
    /// reads from a call's brackets at load.
    pub(super) fn unalias<'t>(
        &self,
        mut file: FileId,
        mut ty: &'t ast::Type,
        mut given: Given<'t>,
    ) -> (FileId, &'t ast::Type, Given<'t>)
    where
        'p: 't,
    {
        for _ in 0..ALIAS_DEPTH {
            if let Some((at, written, outer)) = given.get(ty) {
                (file, ty, given) = (at, written, outer);
                continue;
            }
            let (name, args) = match &ty.kind {
                TypeKind::Named(name) => (name, &[][..]),
                TypeKind::Applied { name, args } => (&**name, args.as_slice()),
                _ => break,
            };
            let Some((pkg, decl)) = self.decl_named(file, name) else {
                break;
            };
            let DeclValue::Alias(alias) = &decl.value else {
                break;
            };
            given = given.taken(&alias.type_params, args, file);
            // A local alias is declared in the file that names it.
            file = self.top_file(pkg, decl).unwrap_or(file);
            ty = &alias.ty;
        }
        (file, ty, given)
    }

    /// Binds `name` to `value` in the innermost scope, measured and paid for, with the zero
    /// `math.sum` gives it when it is an empty list.
    fn bind(
        &mut self,
        frame: &mut Frame<'p>,
        name: &'p str,
        value: Value,
        zero: Option<Value>,
    ) -> Flow<()> {
        let size = self.measured(&value)?;
        if let Some(scope) = frame.scopes.last_mut() {
            scope.insert(name, Local { value, size, zero });
        }
        Ok(())
    }

    /// `value`'s size, paid for: past a bound on one value (§5.2), it stops the proc. The
    /// depth is checked before the size is walked, as a constant's is.
    fn measured(&mut self, value: &Value) -> Flow<Size> {
        if nests_deeper(value, MAX_DEPTH) {
            return Err(Stop::TooDeep);
        }
        let mut size = Size::default();
        measure(value, &mut size).map_err(Stop::TooLarge)?;
        self.pay(size)?;
        Ok(size)
    }

    /// Pays for copying or measuring a value of `size`: a step for each value it holds and
    /// for each [`TEXT_PER_STEP`] bytes of its text, so what a proc builds cannot outgrow
    /// the steps it ran.
    fn pay(&mut self, size: Size) -> Flow<()> {
        self.tick(size.values.saturating_add(size.text / TEXT_PER_STEP))
    }

    /// Spends `steps` of the load's [`MAX_LOAD_STEPS`].
    fn tick(&mut self, steps: usize) -> Flow<()> {
        self.memo.steps = self.memo.steps.saturating_add(steps);
        if self.memo.steps > MAX_LOAD_STEPS {
            return Err(Stop::Steps);
        }
        Ok(())
    }

    /// Enters a call, a statement or an expression: a step, and a level of nesting that
    /// the caller leaves, as no more than [`MAX_DEPTH`] of them nest.
    fn nest(&mut self) -> Flow<()> {
        if self.memo.nesting >= MAX_DEPTH {
            return Err(Stop::Nested);
        }
        self.tick(1)?;
        self.memo.nesting += 1;
        Ok(())
    }
}

/// Each place of `pattern` with the value `value` carries there when the pattern's member is
/// `value`'s; `None` when it is not, or the pattern is of another case. A result's `Ok(v)`
/// and `Err(e)` are members no enum declares with a value.
fn matched<'p, 'v>(
    pattern: &'p Pattern,
    value: &'v Value,
) -> Option<Vec<(&'p PatternPlace, &'v Value)>> {
    match (&pattern.kind, value) {
        (PatternKind::Any | PatternKind::Error, _) => Some(Vec::new()),
        (PatternKind::Bind(place), value) => Some(vec![(place, value)]),
        (PatternKind::Member { name, places }, Value::Str(word)) => {
            let bare = places.as_ref().is_none_or(Vec::is_empty);
            (bare && name.name == *word).then(Vec::new)
        }
        (
            PatternKind::Member { name, places },
            Value::Member {
                name: member,
                values,
            },
        ) if name.name == *member => Some(places.iter().flatten().zip(values).collect()),
        _ => None,
    }
}

/// An operator's value: its fault fails the proc, and a pairing of the wrong types is the
/// checker's.
fn op_value(result: Result<Option<Value>, OpFault>) -> Flow<Value> {
    match result {
        Ok(Some(value)) => Ok(value),
        Ok(None) => Err(Stop::Stuck),
        Err(fault) => Err(Stop::Fail(fault.message().to_owned())),
    }
}

/// The fault of index `at` of a list of `len` items, in the engine's words.
fn out_of_range(at: i64, len: usize) -> String {
    let noun = if len == 1 { "item" } else { "items" };
    format!("index {at} is out of range for a list of {len} {noun}")
}

/// `args` with the values they evaluated to, each with its name when it is named.
fn passed(args: &[Arg], values: Vec<Value>) -> Vec<(Option<&str>, Value)> {
    args.iter()
        .zip(values)
        .map(|(arg, value)| (arg.name.as_ref().map(|name| name.name.as_str()), value))
        .collect()
}

/// "`call`() cannot run at load: it reaches …" at `span`, a call of a proc that reaches
/// `found`, which is at `at`, `daemon.afk:12`, through the procs `chain`.
fn reaches_at_load(span: Span, call: &str, found: &Found, at: &str, chain: &[&str]) -> Diagnostic {
    reaches(span, &format!("{call}()"), found, at, chain)
}

/// `test "name" cannot run at load: it reaches …` at `span`, a test whose body, or a proc it
/// calls, reaches `found`, which is at `at`, through the procs `chain` (§3.8): the words of a
/// proc called at load.
fn test_reaches(span: Span, name: &str, found: &Found, at: &str, chain: &[&str]) -> Diagnostic {
    reaches(span, &format!("test \"{name}\""), found, at, chain)
}

/// "`head` cannot run at load: it reaches …" at `span`, with the hint every one carries.
fn reaches(span: Span, head: &str, found: &Found, at: &str, chain: &[&str]) -> Diagnostic {
    let what = &found.what;
    let through = match chain {
        [] | [_] => String::new(),
        chain => format!(", through {}", chain.join(" -> ")),
    };
    let hint = match &found.local {
        Some(name) => format!(
            "a proc called at load declares no local definitions: move {name} to the top level"
        ),
        None => format!(
            "a proc called at load computes from its arguments, constants and the std functions \
             that run at load; run {what} in a slot"
        ),
    };
    Diagnostic::error(
        span,
        format!("{head} cannot run at load: it reaches {what} at {at}{through}"),
    )
    .hint(hint)
}

/// "`name`() cannot run at load: …" at `span`, a call in a setting or a parameter's default
/// of the local proc `name`.
fn local_proc_at_load(span: Span, name: &str) -> Diagnostic {
    Diagnostic::error(
        span,
        format!(
            "{name}() cannot run at load: a proc called at load is a top-level one, and {name} \
             is local"
        ),
    )
    .hint(format!("move {name} to the top level of the file"))
}

/// "jail cycle: …" at `span`, a call in a setting of a definition of kind `kind` whose
/// proc reads the definition back, through the definitions and procs `chain`.
fn definition_cycle(span: Span, kind: &str, chain: &[&str]) -> Diagnostic {
    Diagnostic::error(span, format!("{kind} cycle: {}", chain.join(" -> ")))
        .hint(format!("a {kind} cannot depend on itself"))
}

/// "`call`() failed at load: …" at `span`, a call of a proc or a std function that failed
/// with `reason`.
fn failed_at_load(span: Span, call: &str, reason: &str) -> Diagnostic {
    Diagnostic::error(span, format!("{call}() failed at load: {reason}")).hint(
        "a call at load fails the load where it would fail a run; set what it reads where the \
         config loads, give what it reads a fallback, or call it in a slot",
    )
}

/// "`call`() cannot run at load: math.sum of an empty list …" at `span`, a call that sums an
/// empty list whose item type no written type gives.
fn no_item_type_at_load(span: Span, call: &str) -> Diagnostic {
    Diagnostic::error(span, format!("{call}() cannot run at load: {NO_ITEM_TYPE}")).hint(
        "write the list's type where it is bound, as in xs: list[float] = [ ], or call it in a \
         slot",
    )
}

/// "`call`() cannot run at load: `decode` in `proc` reads its type parameter …" at `span`, a
/// call whose proc, or one it calls, decodes a type that names the type parameter `param` of
/// `proc` (§8.7, §14.10).
fn decode_type_parameter_at_load(
    span: Span,
    call: &str,
    decode: &str,
    param: &str,
    proc: &str,
) -> Diagnostic {
    let reason = type_parameter_reason(decode, param, proc);
    Diagnostic::error(span, format!("{call}() cannot run at load: {reason}")).hint(format!(
        "a call at load decodes a type written out in full; decode it in a slot, or write its \
         type without {param}"
    ))
}

/// Why a `json.decode` that reads type parameter `param` of `proc` stops a proc at load.
fn type_parameter_reason(decode: &str, param: &str, proc: &str) -> String {
    format!("{decode} in {proc} reads its type parameter {param}, whose type is not known at load")
}

/// Whether type `ty`, as it is written, names `param` anywhere in it: a bare name that is
/// `param`, in a list, optional, map, result, an applied name's types or a proc type.
fn names_type_parameter(ty: &ast::Type, param: &str) -> bool {
    match &ty.kind {
        TypeKind::Named(name) => matches!(name.segments.as_slice(), [only] if only.name == param),
        TypeKind::List(item) | TypeKind::Optional(item) => names_type_parameter(item, param),
        TypeKind::Map(one, other) | TypeKind::Result(one, other) => {
            names_type_parameter(one, param) || names_type_parameter(other, param)
        }
        TypeKind::Applied { args, .. } => args.iter().any(|arg| names_type_parameter(arg, param)),
        TypeKind::Proc(sig) => {
            let params = sig.params.iter().filter_map(|p| p.ty.as_ref());
            params
                .chain(&sig.rets)
                .any(|ty| names_type_parameter(ty, param))
        }
        _ => false,
    }
}

/// Why `math.sum` of an empty list stops a proc at load.
const NO_ITEM_TYPE: &str = "math.sum of an empty list is 0 or 0.0 by the list's item type, which \
                            is not known at load";

/// Why a proc running at load stopped after [`MAX_LOAD_STEPS`] steps.
fn steps_reason() -> String {
    format!("ran past the load's {MAX_LOAD_STEPS} steps")
}

/// Why a proc running at load stopped nesting past [`MAX_DEPTH`].
fn nesting_reason() -> String {
    format!("nests deeper than {MAX_DEPTH} at load")
}

/// "`name`() cannot run at load" at `span`: a std function that does not run at load,
/// called directly in a constant, a setting or a parameter's default; one that draws a
/// `random` value says it is only known at run time.
fn std_not_at_load(span: Span, name: &str, random: bool) -> Diagnostic {
    let why = if random {
        ": its value is only known at run time"
    } else {
        ""
    };
    Diagnostic::error(span, format!("{name}() cannot run at load{why}")).hint(format!(
        "a call at load runs the std functions that compute from their arguments, and env.get, \
         os.platform and os.hostname; call {name} in a slot"
    ))
}

/// "`call`() ran past the load's … steps" at `span`, the call that took the load past
/// [`MAX_LOAD_STEPS`].
fn past_the_steps(span: Span, call: &str) -> Diagnostic {
    Diagnostic::error(span, format!("{call}() {}", steps_reason())).hint(format!(
        "the procs a load calls run at most {MAX_LOAD_STEPS} steps in all; compute less at \
         load, or call it in a slot"
    ))
}

/// "`call`() nests deeper than … at load" at `span`, a call whose procs nest past
/// [`MAX_DEPTH`].
fn nests_too_deep(span: Span, call: &str) -> Diagnostic {
    Diagnostic::error(span, format!("{call}() {}", nesting_reason())).hint(format!(
        "a proc called at load, with the procs it calls, nests calls, statements and \
             expressions at most {MAX_DEPTH} deep"
    ))
}
