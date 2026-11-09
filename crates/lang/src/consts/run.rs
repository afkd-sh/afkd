//! Calls at load (lang-v2 §5.2): what a constant's value calls, run as the constant is
//! evaluated, and what a setting or a parameter's default calls (§5.3, §6.2), run as it is
//! walked, before the checker and the IR exist. The prelude's `len`, `contains`, `has_key`
//! and `bind` give the value the engine's evaluator would. A top-level proc runs over its
//! syntax tree once a static scan of its body, and of every proc it calls, finds that it only
//! computes. It may fail, and it is bounded by the load's steps, by how deep it nests, and by
//! a value's bounds. What the checker or the resolver reports stops it without a message, so
//! nothing is reported twice.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::ast::{
    self, Arg, AssignOp, BinaryOp, Block, DeclValue, Else, Expr, ExprKind, FieldInit, ForIter,
    ForStmt, IfStmt, MatchStmt, Member, Pattern, PatternKind, QName, Stmt, StmtKind, StrPart,
};
use crate::diag::{Diagnostic, Span};
use crate::package::FileId;
use crate::parser::{result_member, MAX_DEPTH, OK_MEMBER};
use crate::resolve::{flatten, identity, member_key, member_span, Resolver, Target};
use crate::stdlib::{self, os_platform};

use super::{
    apply_binary, apply_unary, enum_member, measure, nests_deeper, std_enum_member, value_too_deep,
    value_too_large, Bound, BoundProc, Cx, Entries, Node, OpFault, ProcRef, Size, State, Value,
};

/// The prelude functions a constant, a setting or a parameter's default calls at load
/// (§3.3).
const BUILTINS: [&str; 3] = ["len", "contains", "has_key"];

/// The most steps the procs a load calls run in all (§5.2).
const MAX_LOAD_STEPS: usize = 1_000_000;

/// The bytes of text one step pays for, where a value read, bound, assigned, passed or
/// returned costs a step for each value it holds and for each this many bytes of its text.
const TEXT_PER_STEP: usize = 64;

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
    /// A member it builds, by name: `.ok(…)`, `.failed(…)`, `Status.failed(…)` (§5.2).
    Member(String),
    /// A function that runs at load: `len`, `contains`, `has_key`, `fail`, `bind`,
    /// `env.get`, `os.platform` or `os.hostname`.
    Builtin(&'static str),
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
    file: FileId,
    span: Span,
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
    /// The top-level constants and instances it reads, in source order.
    reads: Vec<Node<'p>>,
    /// The top-level procs it calls, in source order.
    calls: Vec<ProcAt<'p>>,
}

/// What a scan of one proc found, in source order.
enum Event<'p> {
    /// A thing that does not only compute.
    Found(Rc<Found>),
    /// A call of a top-level proc, whose own reach is this proc's.
    Calls(ProcAt<'p>),
}

/// Why a proc running at load stopped before it gave its values.
enum Stop {
    /// `return`, with its values.
    Return(Vec<Value>),
    /// `break`.
    Break,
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
    /// What the checker or the resolver reports: the proc gives no value, silently.
    Stuck,
}

/// What running a part of a proc gives, or why it stopped.
type Flow<T> = Result<T, Stop>;

/// A proc running at load: its file, and its locals, a scope per block, innermost last.
struct Frame<'p> {
    file: FileId,
    scopes: Vec<HashMap<&'p str, Local>>,
    /// It evaluates a parameter's default, where nothing is called but `env.get`, procs,
    /// `bind`, `len`, `contains` and `has_key` (§6.2).
    default: bool,
}

/// A local's value, and its size, measured when it was bound or last assigned.
struct Local {
    value: Value,
    size: Size,
}

/// One step of an assignment's target after its root: a key or field, or a list index.
enum Step {
    Key(String),
    Index(i64),
}

impl Frame<'_> {
    /// A frame in `file` with one empty scope.
    fn new(file: FileId, default: bool) -> Self {
        Self {
            file,
            scopes: vec![HashMap::new()],
            default,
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
    /// The top-level constants and instances it reads, in source order.
    reads: Vec<Node<'p>>,
}

impl<'p> Scan<'_, 'p, '_> {
    fn found(&mut self, what: impl Into<String>, span: Span) {
        self.found_def(what, None, span);
    }

    /// [`found`](Self::found), a read of the top-level definition at `def`, if one.
    fn found_def(&mut self, what: impl Into<String>, def: Option<(FileId, usize)>, span: Span) {
        let found = Found {
            what: what.into(),
            local: None,
            def,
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
                    .extend(names.iter().map(|name| name.name.as_str()));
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
            StmtKind::Shell(_) => self.found("a `$` command", stmt.span),
            StmtKind::Return(values) => {
                for value in values {
                    self.expr(value);
                }
            }
            StmtKind::Block(block) => self.block(block),
            StmtKind::Expr(value) => self.expr(value),
            StmtKind::Break => {}
            // Local definitions are registered after constants are evaluated, so a proc
            // running at load cannot name one.
            StmtKind::Decl(decl) => {
                let name = decl.name.name.clone();
                self.events.push(Event::Found(Rc::new(Found {
                    what: format!("the local definition {name}"),
                    local: Some(name),
                    def: None,
                    file: self.file,
                    span: decl.name.span,
                })));
            }
        }
    }

    fn if_stmt(&mut self, stmt: &'p IfStmt) {
        self.expr(&stmt.cond);
        self.block(&stmt.then);
        match &stmt.else_ {
            Some(Else::If(next)) => self.if_stmt(next),
            Some(Else::Block(block)) => self.block(block),
            None => {}
        }
    }

    fn match_stmt(&mut self, stmt: &'p MatchStmt) {
        self.expr(&stmt.value);
        for arm in &stmt.arms {
            let bound = arm.pattern.bindings().into_iter();
            self.locals.extend(bound.map(|name| name.name.as_str()));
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
                match self
                    .resolver
                    .callee(self.file, &|name| locals.contains(name), callee)
                {
                    Callee::Reaches(what) => self.found(what, callee.span),
                    Callee::Proc(proc) => self.events.push(Event::Calls(proc)),
                    Callee::Member(_) | Callee::Builtin(_) | Callee::Open => {}
                }
                // A callee that is no name chain is an expression of its own.
                let (root, _) = flatten(callee);
                if !matches!(root.kind, ExprKind::Name(_) | ExprKind::EnumValue(_)) {
                    self.expr(root);
                }
                for arg in args {
                    self.expr(&arg.value);
                }
            }
            ExprKind::Shell(_) => self.found("a `$` command", expr.span),
            ExprKind::With(_) => self.found("a `with`", expr.span),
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
    /// an instance, which the proc reads as a value, or a definition, or a package's, which
    /// is not a value a proc computes (§5.2).
    fn read(&mut self, name: &str, member: Option<&Member>, span: Span) {
        if self.locals.contains(name) {
            return;
        }
        let (pkg, decl, span) = match (self.resolver.lookup(self.file, name), member) {
            (Some(Target::Decl { pkg, decl }), _) => (pkg, decl, span),
            (Some(Target::Package(pkg)), Some(member)) => {
                match self.resolver.tables[pkg].get(member_key(member).as_str()) {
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
    /// Runs each call `expr`, a setting's value or a parameter's default written in `file`,
    /// makes at load (§5.3, §6.2), and records what it gives by the call's span: a top-level
    /// proc's, `len`'s, `contains`'s or `has_key`'s. `owner` is the definition the setting is
    /// of, which a proc it calls cannot read back. A call of a local proc is reported, as it
    /// is not bound at load. Any other call is the IR builder's, and its arguments are
    /// searched for calls in turn; code is not, as it never runs at load.
    pub(crate) fn load_calls_in(
        &mut self,
        file: FileId,
        owner: Option<&'p ast::Decl>,
        expr: &'p Expr,
    ) {
        match &expr.kind {
            ExprKind::Call { callee, args } => match self.callee(file, &|_| false, callee) {
                Callee::Proc(_) => self.record_load_call(file, owner, expr.span, callee, args),
                Callee::Builtin(name) if BUILTINS.contains(&name) || name == "bind" => {
                    self.record_load_call(file, owner, expr.span, callee, args);
                }
                _ => {
                    if let Some(name) = self.local_proc(file, callee) {
                        self.push(file, local_proc_at_load(expr.span, name));
                    }
                    for arg in args {
                        self.load_calls_in(file, owner, &arg.value);
                    }
                }
            },
            ExprKind::If(_) | ExprKind::Match(_) | ExprKind::With(_) | ExprKind::Shell(_) => {}
            _ => {
                for sub in expr.subexprs() {
                    self.load_calls_in(file, owner, sub);
                }
            }
        }
    }

    /// Runs `callee(args)`, a call at `span` of `file` that a setting of `owner` or a
    /// parameter's default makes, as a constant's call runs, and records its value. Its
    /// arguments' reads count against one value's bound and the load's, as a constant's do
    /// (§4.1).
    fn record_load_call(
        &mut self,
        file: FileId,
        owner: Option<&'p ast::Decl>,
        span: Span,
        callee: &'p Expr,
        args: &'p [Arg],
    ) {
        // The walk reported every name in the call already.
        let cx = Cx {
            file,
            local: true,
            calls: true,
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

    /// `callee(args)`, called at `span` in a top-level constant's value, or in a setting of
    /// `reader`: a prelude function that loads, over its arguments evaluated as the
    /// constant's value is, or a top-level proc, run at load. A proc that reads `reader`
    /// back is a cycle. A local proc, in a setting or a default, is reported as not bound at
    /// load. Any other call is reported as not known at load.
    pub(super) fn load_call(
        &mut self,
        cx: Cx,
        span: Span,
        callee: &'p Expr,
        args: &'p [Arg],
        reader: Option<&'p ast::Decl>,
    ) -> Option<Value> {
        let found = self.callee(cx.file, &|_| false, callee);
        match found {
            Callee::Proc(_) => {}
            Callee::Builtin("bind") => return self.load_bind(cx, args),
            Callee::Builtin(name) if BUILTINS.contains(&name) => {}
            _ if cx.setting => {
                if let Some(name) = self.local_proc(cx.file, callee) {
                    self.push(cx.file, local_proc_at_load(span, name));
                }
                return None;
            }
            _ => return self.not_load_time(cx, span, "a call"),
        }
        // Every value is evaluated, so every name in them resolves.
        let values: Vec<Option<Value>> = args.iter().map(|arg| self.eval(cx, &arg.value)).collect();
        let proc = match found {
            Callee::Proc(proc) => proc,
            // Their parameters are positional, so a named argument is the checker's.
            Callee::Builtin(_) if args.iter().any(|arg| arg.name.is_some()) => return None,
            Callee::Builtin(name) => {
                return builtin(name, &values.into_iter().collect::<Option<Vec<_>>>()?)
            }
            Callee::Member(_) | Callee::Reaches(_) | Callee::Open => return None,
        };
        // A call before this one ran past the load's steps, and said so.
        if self.memo.steps > MAX_LOAD_STEPS {
            return None;
        }
        let call = self.text(cx.file, callee.span);
        // A top-level proc reads none of the local definitions in scope at the call.
        if let Some(found) = self.at_top(|this| this.reach(proc)) {
            let cycle =
                reader.and_then(|reader| self.read_back(cx.file, span, reader, proc, &found));
            if let Some(cycle) = cycle {
                self.push(cx.file, cycle);
                return None;
            }
            let source = self.program.source(found.file);
            let at = format!(
                "{}:{}",
                source.path(),
                source.position(found.span.start).line
            );
            let chain = self.reach_chain(proc);
            self.push(cx.file, reaches_at_load(span, call, &found, &at, &chain));
            return None;
        }
        let values = values.into_iter().collect::<Option<Vec<_>>>()?;
        let passed = args
            .iter()
            .zip(values)
            .map(|(arg, value)| (arg.name.as_ref().map(|name| name.name.as_str()), value))
            .collect();
        let stop = match self.at_top(|this| this.run_proc(proc, passed)) {
            Ok(mut values) if values.len() == 1 => return values.pop(),
            // A proc that gives no value, or several, is the checker's.
            Ok(_) | Err(Stop::Stuck | Stop::Return(_) | Stop::Break) => return None,
            Err(stop) => stop,
        };
        let diagnostic = match stop {
            Stop::Fail(reason) => failed_at_load(span, call, &reason),
            Stop::Steps => past_the_steps(span, call),
            Stop::Nested => nests_too_deep(span, call),
            Stop::TooLarge(over) => value_too_large(span, over, Bound::Value),
            Stop::TooDeep => value_too_deep(span),
            Stop::Stuck | Stop::Return(_) | Stop::Break => return None,
        };
        self.push(cx.file, diagnostic);
        None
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
        chain.extend(self.reach_chain(proc));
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
        let (root, members) = flatten(callee);
        let value = || Callee::Reaches(format!("the proc value {}", self.text(file, callee.span)));
        let name = match &root.kind {
            ExprKind::EnumValue(member) if members.is_empty() => {
                return Callee::Member(member.name.clone())
            }
            ExprKind::Name(name) if name == "_" => return Callee::Open,
            ExprKind::Name(name) if !is_local(name) => name,
            _ => return value(),
        };
        let shown = self.text(file, root.span);
        let members: Vec<&Member> = members.iter().map(|(member, _)| *member).collect();
        match (self.lookup(file, name), members.as_slice()) {
            (Some(Target::Prelude(p)), [])
                if BUILTINS.contains(&p) || p == "fail" || p == "bind" =>
            {
                Callee::Builtin(p)
            }
            (Some(Target::Prelude(p)), []) => Callee::Reaches(p.to_owned()),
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
                DeclValue::Const(_) | DeclValue::Instance(_) => value(),
                _ => Callee::Open,
            },
            (Some(Target::Package(pkg)), [member, rest @ ..]) => {
                let Some(top) = self.tables[pkg].get(member_key(member).as_str()) else {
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
                    (_, DeclValue::Const(_) | DeclValue::Instance(_)) => value(),
                    _ => Callee::Open,
                }
            }
            (Some(Target::Std(ns)), [Member::Name(member)]) => match (ns, member.name.as_str()) {
                ("env", "get") => Callee::Builtin("env.get"),
                ("os", "platform") => Callee::Builtin("os.platform"),
                ("os", "hostname") => Callee::Builtin("os.hostname"),
                _ if stdlib::lookup(Some(ns), &member.name).is_some() => {
                    Callee::Reaches(self.text(file, callee.span).to_owned())
                }
                _ => Callee::Open,
            },
            (Some(Target::Plugin), [_]) => Callee::Reaches(self.text(file, callee.span).to_owned()),
            _ => Callee::Open,
        }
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
            DeclValue::Const(_) | DeclValue::Instance(_) => value(),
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
    /// Worked out post-order on a work stack, so a call chain of any length is scanned in
    /// constant stack. A proc already on the stack is recursion, which the checker reports,
    /// and reaches nothing through that call.
    fn reach(&mut self, root: ProcAt<'p>) -> Option<Rc<Found>> {
        if !self.memo.procs.contains_key(&root.key()) {
            let (events, reads) = self.scan(root);
            let mut stack = vec![(root, events, reads, 0)];
            while let Some((proc, events, _, next)) = stack.last_mut() {
                let proc = *proc;
                let reach = match events.get(*next) {
                    None => None,
                    Some(Event::Found(found)) => Some((Rc::clone(found), None)),
                    Some(Event::Calls(callee)) => {
                        let callee = *callee;
                        match self.memo.procs.get(&callee.key()).map(|s| &s.reach) {
                            Some(Some(reach)) => {
                                Some((Rc::clone(&reach.found), Some(callee.key())))
                            }
                            Some(None) => {
                                *next += 1;
                                continue;
                            }
                            None if stack.iter().any(|(on, ..)| on.key() == callee.key()) => {
                                if let Some((.., next)) = stack.last_mut() {
                                    *next += 1;
                                }
                                continue;
                            }
                            None => {
                                let (events, reads) = self.scan(callee);
                                stack.push((callee, events, reads, 0));
                                continue;
                            }
                        }
                    }
                };
                let Some((_, events, reads, _)) = stack.pop() else {
                    break;
                };
                let reach = reach.map(|(found, through)| Reach {
                    proc: self.proc_identity(proc),
                    found,
                    through,
                });
                let calls = events
                    .into_iter()
                    .filter_map(|event| match event {
                        Event::Calls(callee) => Some(callee),
                        Event::Found(_) => None,
                    })
                    .collect();
                let scanned = Scanned {
                    reach,
                    reads,
                    calls,
                };
                self.memo.procs.insert(proc.key(), scanned);
            }
        }
        let reach = self.memo.procs.get(&root.key())?.reach.as_ref()?;
        Some(Rc::clone(&reach.found))
    }

    /// The top-level constants and instances read by the procs `expr`, a top-level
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
            if self.reach(proc).is_none() {
                self.proc_deps(proc, &mut Vec::new(), &mut seen, &mut deps);
            }
        }
        deps
    }

    /// The top-level procs `expr`, written in `file`, calls, in source order.
    fn called_procs(&self, file: FileId, expr: &'p Expr, out: &mut Vec<ProcAt<'p>>) {
        if let ExprKind::Call { callee, .. } = &expr.kind {
            if let Callee::Proc(proc) = self.callee(file, &|_| false, callee) {
                out.push(proc);
            }
        }
        for sub in expr.subexprs() {
            self.called_procs(file, sub, out);
        }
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
    fn reach_chain(&self, root: ProcAt<'p>) -> Vec<&str> {
        let mut chain = Vec::new();
        let mut at = Some(root.key());
        while let Some(Some(reach)) = at.and_then(|key| self.memo.procs.get(&key).map(|s| &s.reach))
        {
            chain.push(reach.proc.as_str());
            at = reach.through;
        }
        chain
    }

    /// The events of `proc`'s parameter defaults and body, and the top-level constants and
    /// instances they read, each in source order.
    fn scan(&self, proc: ProcAt<'p>) -> (Vec<Event<'p>>, Vec<Node<'p>>) {
        let mut scan = Scan {
            resolver: self,
            file: proc.file,
            locals: HashSet::new(),
            events: Vec::new(),
            reads: Vec::new(),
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

    /// Runs `proc` with `args`, each named or not, in a frame of its own: its values, one
    /// for a proc of one return type. Entering a proc already running is recursion, which
    /// the checker reports.
    fn run_proc(
        &mut self,
        proc: ProcAt<'p>,
        args: Vec<(Option<&'p str>, Value)>,
    ) -> Flow<Vec<Value>> {
        if self.memo.calls.iter().any(|on| on.key() == proc.key()) {
            return Err(Stop::Stuck);
        }
        self.nest()?;
        self.memo.calls.push(proc);
        let out = self.run_body(proc, args);
        self.memo.calls.pop();
        self.memo.nesting -= 1;
        out
    }

    /// `proc`'s parameters bound to `args` as the engine binds them, by position, then by
    /// name, then by default, and its body run.
    fn run_body(
        &mut self,
        proc: ProcAt<'p>,
        args: Vec<(Option<&'p str>, Value)>,
    ) -> Flow<Vec<Value>> {
        let mut positional = Vec::new();
        let mut named = HashMap::new();
        for (name, value) in args {
            match name {
                Some(name) => {
                    named.insert(name, value);
                }
                None => positional.push(value),
            }
        }
        let mut positional = positional.into_iter();
        let mut frame = Frame::new(proc.file, false);
        for param in &proc.proc.params {
            let name = param.name.name.as_str();
            let passed = match param.named_only {
                Some(_) => named.remove(name),
                None => positional.next().or_else(|| named.remove(name)),
            };
            let value = match (passed, &param.default) {
                (Some(value), _) => value,
                (None, Some(default)) => {
                    self.run_expr(&mut Frame::new(proc.file, true), default)?
                }
                (None, None) => return Err(Stop::Stuck),
            };
            if name != "_" {
                self.bind(&mut frame, name, value)?;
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
            Err(Stop::Break) => return Err(Stop::Stuck),
            Err(stop) => return Err(stop),
        };
        for value in &values {
            self.measured(value)?;
        }
        Ok(values)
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
        self.nest()?;
        let out = match &stmt.kind {
            StmtKind::Expr(value) => self.run_expr(frame, value).map(Some),
            StmtKind::If(stmt) if stmt.ends_in_else() => self.run_if(frame, stmt, true),
            StmtKind::Match(stmt) => self.run_match(frame, stmt, true),
            _ => self.run_stmt_kind(frame, stmt).map(|()| None),
        };
        self.memo.nesting -= 1;
        out
    }

    fn run_stmt(&mut self, frame: &mut Frame<'p>, stmt: &'p Stmt) -> Flow<()> {
        self.nest()?;
        let out = self.run_stmt_kind(frame, stmt);
        self.memo.nesting -= 1;
        out
    }

    fn run_stmt_kind(&mut self, frame: &mut Frame<'p>, stmt: &'p Stmt) -> Flow<()> {
        match &stmt.kind {
            StmtKind::Let { name, value, .. } => {
                let value = self.run_expr(frame, value)?;
                self.bind(frame, &name.name, value)
            }
            StmtKind::LetMany { names, value } => {
                let values = self.run_values(frame, value)?;
                if values.len() != names.len() {
                    return Err(Stop::Stuck);
                }
                for (name, value) in names.iter().zip(values) {
                    if name.name != "_" {
                        self.bind(frame, &name.name, value)?;
                    }
                }
                Ok(())
            }
            StmtKind::Assign { target, op, value } => {
                if target.is_discard() {
                    return self.run_expr(frame, value).map(drop);
                }
                let (root, path) = self.run_place(frame, target)?;
                let value = self.run_expr(frame, value)?;
                self.assign(frame, root, &path, *op, value)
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
                        self.assign(frame, root, &path, AssignOp::Set, value)?;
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
            StmtKind::Block(block) => self.run_block(frame, block, false).map(drop),
            // A call on its own drops its values (§7.9).
            StmtKind::Expr(value) => self.run_values(frame, value).map(drop),
            // The scan refused each of these before the proc ran.
            StmtKind::Parallel { .. }
            | StmtKind::With { .. }
            | StmtKind::Shell(_)
            | StmtKind::Decl(_) => Err(Stop::Stuck),
        }
    }

    /// `if … else …`, the value of the block that runs when `tail` (§7.4).
    fn run_if(
        &mut self,
        frame: &mut Frame<'p>,
        stmt: &'p IfStmt,
        tail: bool,
    ) -> Flow<Option<Value>> {
        let Value::Bool(holds) = self.run_expr(frame, &stmt.cond)? else {
            return Err(Stop::Stuck);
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

    /// `match` (§7.12): the first arm whose pattern takes the value runs, in a scope of its
    /// own holding what the pattern binds; its value when `tail`.
    fn run_match(
        &mut self,
        frame: &mut Frame<'p>,
        stmt: &'p MatchStmt,
        tail: bool,
    ) -> Flow<Option<Value>> {
        let value = self.run_expr(frame, &stmt.value)?;
        // A value no arm takes is the checker's.
        let Some((arm, bound)) = stmt
            .arms
            .iter()
            .find_map(|arm| takes(&arm.pattern, &value).map(|bound| (arm, bound)))
        else {
            return Err(Stop::Stuck);
        };
        frame.scopes.push(HashMap::new());
        let out = (|| {
            for (name, value) in bound {
                self.bind(frame, name, value)?;
            }
            match &arm.body.kind {
                StmtKind::Block(block) => self.run_stmts(frame, &block.stmts, tail),
                _ if tail => self.run_tail(frame, &arm.body),
                _ => self.run_stmt(frame, &arm.body).map(|()| None),
            }
        })();
        frame.scopes.pop();
        out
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
                    self.bind(frame, &bind.name, value)?;
                }
            }
            self.run_stmts(frame, &stmt.body.stmts, false)
        })();
        frame.scopes.pop();
        match out {
            Ok(_) => Ok(true),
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

    /// `root` and `path` `op` `value` (§7.3), as the engine assigns: `=` sets a map's key
    /// whether it is there or not, and the local is measured again.
    fn assign(
        &mut self,
        frame: &mut Frame<'p>,
        root: &str,
        path: &[Step],
        op: AssignOp,
        value: Value,
    ) -> Flow<()> {
        // A constant, or a name that is no local, is the checker's.
        let local = frame.get_mut(root).ok_or(Stop::Stuck)?;
        let mut slot = &mut local.value;
        for (i, step) in path.iter().enumerate() {
            let last = i + 1 == path.len();
            slot = match (step, slot) {
                (Step::Key(key), Value::Map(entries)) => {
                    if last && op == AssignOp::Set && !entries.contains_key(key) {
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
        *slot = match op {
            AssignOp::Set => value,
            AssignOp::Add | AssignOp::Sub => {
                let op = match op {
                    AssignOp::Sub => BinaryOp::Sub,
                    _ => BinaryOp::Add,
                };
                let old = std::mem::replace(slot, Value::Nil);
                op_value(apply_binary(op, old, value))?
            }
        };
        let local = frame.get_mut(root).ok_or(Stop::Stuck)?;
        local.size = self.measured(&local.value)?;
        Ok(())
    }

    /// `expr`'s values: a call's, or the one value of any other expression.
    fn run_values(&mut self, frame: &mut Frame<'p>, expr: &'p Expr) -> Flow<Vec<Value>> {
        match &expr.kind {
            ExprKind::Call { callee, args } => {
                self.nest()?;
                let out = self.run_call(frame, callee, args);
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
            ExprKind::Name(name) => self.run_name(frame, name),
            ExprKind::EnumValue(member) => Ok(Value::Str(member.name.clone())),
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
            ExprKind::StructLit { name, fields } => self.run_struct(frame, name, fields),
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
            // `nil` and a result's `.err` take the right side, which runs only then; a
            // result's `.ok` gives its value (§5.4, §6.4).
            ExprKind::Binary {
                op: BinaryOp::Coalesce,
                lhs,
                rhs,
                ..
            } => match self.run_expr(frame, lhs)? {
                Value::Nil => self.run_expr(frame, rhs),
                Value::Member { name, mut values }
                    if result_member(&name).is_some() && values.len() == 1 =>
                {
                    if name == OK_MEMBER {
                        values.pop().ok_or(Stop::Stuck)
                    } else {
                        self.run_expr(frame, rhs)
                    }
                }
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
                    (Value::List(mut items), Value::Int(at)) => {
                        let len = items.len();
                        match usize::try_from(at).ok().filter(|&i| i < len) {
                            Some(i) => Ok(items.swap_remove(i)),
                            None => Err(Stop::Fail(out_of_range(at, len))),
                        }
                    }
                    // A missing key is `nil` (§5.7).
                    (Value::Map(mut entries), Value::Str(key)) => {
                        Ok(entries.remove(&key).unwrap_or(Value::Nil))
                    }
                    _ => Err(Stop::Stuck),
                }
            }
            ExprKind::Call { callee, args } => {
                let mut values = self.run_call(frame, callee, args)?;
                match values.len() {
                    1 => values.pop().ok_or(Stop::Stuck),
                    _ => Err(Stop::Stuck),
                }
            }
            ExprKind::If(stmt) => self.run_if(frame, stmt, true)?.ok_or(Stop::Stuck),
            ExprKind::Match(stmt) => self.run_match(frame, stmt, true)?.ok_or(Stop::Stuck),
            // `self` is the checker's, and the scan refused the rest.
            ExprKind::SelfRef
            | ExprKind::Shell(_)
            | ExprKind::With(_)
            | ExprKind::Type(_)
            | ExprKind::Error => Err(Stop::Stuck),
        }
    }

    /// The value `name` reads: a local's, then a constant's, an instance's or a proc's.
    fn run_name(&mut self, frame: &Frame<'p>, name: &str) -> Flow<Value> {
        if let Some(local) = frame.get(name) {
            self.pay(local.size)?;
            return Ok(local.value.clone());
        }
        match self.lookup(frame.file, name) {
            Some(Target::Decl { pkg, decl }) => self.run_decl(frame.file, pkg, decl),
            _ => Err(Stop::Stuck),
        }
    }

    /// The value of top-level `decl` of `pkg`, read in `file`: a constant's or an
    /// instance's, read as a constant reads it and paid for, or a proc as a value.
    fn run_decl(&mut self, file: FileId, pkg: &'p str, decl: &'p ast::Decl) -> Flow<Value> {
        match &decl.value {
            DeclValue::Const(_) | DeclValue::Instance(_) => {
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
                            _ => (self.run_decl(frame.file, pkg, decl)?, 1),
                        }
                    }
                    Some(Target::Std(ns)) if members.len() > 1 => {
                        let member = std_enum_member(ns, first, members[1].0);
                        (member.ok_or(Stop::Stuck)?, 2)
                    }
                    Some(Target::Decl { decl, .. }) if matches!(decl.value, DeclValue::Enum(_)) => {
                        (enum_member(decl, first).ok_or(Stop::Stuck)?, 1)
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
                Value::Struct { mut fields, .. } => fields.remove(&key).ok_or(Stop::Stuck)?,
                Value::Instance(instance) => {
                    instance.fields.get(&key).cloned().ok_or(Stop::Stuck)?
                }
                _ => return Err(Stop::Stuck),
            };
        }
        Ok(value)
    }

    /// A struct literal `name{ fields }` (§5.8), every field of its type written once.
    fn run_struct(
        &mut self,
        frame: &mut Frame<'p>,
        name: &QName,
        fields: &'p [FieldInit],
    ) -> Flow<Value> {
        let (pkg, decl) = self.decl_named(frame.file, name).ok_or(Stop::Stuck)?;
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
        let count = written.len();
        let out = Entries::first_wins(written);
        if !fields.iter().all(known) || out.len() != count || out.len() != declared.fields.len() {
            return Err(Stop::Stuck);
        }
        Ok(Value::Struct {
            name: identity(pkg, &decl.name.name),
            fields: out,
        })
    }

    /// The values `callee(args)` gives in `frame`.
    fn run_call(
        &mut self,
        frame: &mut Frame<'p>,
        callee: &'p Expr,
        args: &'p [Arg],
    ) -> Flow<Vec<Value>> {
        let found = self.callee(frame.file, &|name| frame.get(name).is_some(), callee);
        // A parameter's default calls nothing but `env.get`, procs, `bind`, `len`,
        // `contains` and `has_key` (§6.2), which the checker reports.
        let at_load = match found {
            Callee::Builtin(name) => {
                name == "env.get" || name == "bind" || BUILTINS.contains(&name)
            }
            Callee::Member(_) | Callee::Proc(_) => true,
            Callee::Reaches(_) | Callee::Open => false,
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
                Value::Member { name, values }
            }
            Callee::Builtin("fail") => {
                let reason = match args.first() {
                    Some(arg) => match self.run_expr(frame, &arg.value)? {
                        Value::Str(reason) => reason,
                        _ => return Err(Stop::Stuck),
                    },
                    None => "failed".to_owned(),
                };
                return Err(Stop::Fail(reason));
            }
            Callee::Builtin("env.get") => {
                let [arg] = args else {
                    return Err(Stop::Stuck);
                };
                if arg.name.as_ref().is_some_and(|name| name.name != "name") {
                    return Err(Stop::Stuck);
                }
                let Value::Str(var) = self.run_expr(frame, &arg.value)? else {
                    return Err(Stop::Stuck);
                };
                (self.opts.env)(&var).map_or(Value::Nil, Value::Str)
            }
            Callee::Builtin("os.platform") if args.is_empty() => {
                Value::Str(os_platform().to_owned())
            }
            Callee::Builtin("os.hostname") if args.is_empty() => Value::Str((self.opts.hostname)()),
            Callee::Builtin(name) if BUILTINS.contains(&name) => {
                // Their parameters are positional, so a named argument is the checker's.
                let mut values = Vec::with_capacity(args.len());
                for arg in args {
                    if arg.name.is_some() {
                        return Err(Stop::Stuck);
                    }
                    values.push(self.run_expr(frame, &arg.value)?);
                }
                builtin(name, &values).ok_or(Stop::Stuck)?
            }
            Callee::Builtin("bind") => {
                let (first, rest) = args.split_first().ok_or(Stop::Stuck)?;
                let proc = self.run_bound_proc(frame, &first.value)?;
                let mut values = Vec::with_capacity(rest.len());
                for arg in rest {
                    let name = arg.name.as_ref().ok_or(Stop::Stuck)?;
                    values.push((name.name.clone(), self.run_expr(frame, &arg.value)?));
                }
                Value::Bound(Box::new(BoundProc {
                    proc,
                    values: Entries::first_wins(values),
                }))
            }
            Callee::Proc(proc) => {
                let mut passed = Vec::with_capacity(args.len());
                for arg in args {
                    let name = arg.name.as_ref().map(|name| name.name.as_str());
                    passed.push((name, self.run_expr(frame, &arg.value)?));
                }
                return self.run_proc(proc, passed);
            }
            // The scan refused what reaches past computing before the proc ran.
            Callee::Builtin(_) | Callee::Reaches(_) | Callee::Open => return Err(Stop::Stuck),
        };
        Ok(vec![value])
    }

    /// The top-level proc `expr`, `bind`'s first argument in `frame`, names directly, by its
    /// identity (§8.6); anything else is the checker's.
    fn run_bound_proc(&self, frame: &Frame<'p>, expr: &'p Expr) -> Flow<ProcRef> {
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
                let top = self.tables[pkg].get(member_key(member).as_str());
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

    /// Binds `name` to `value` in the innermost scope, measured and paid for.
    fn bind(&mut self, frame: &mut Frame<'p>, name: &'p str, value: Value) -> Flow<()> {
        let size = self.measured(&value)?;
        if let Some(scope) = frame.scopes.last_mut() {
            scope.insert(name, Local { value, size });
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

/// What `pattern` binds when it takes `value`, as the engine matches (§7.12); `None` when it
/// does not take it. A result's `.ok(v)` and `.err(e)` are members no enum declares with a
/// value.
fn takes<'a>(pattern: &'a Pattern, value: &Value) -> Option<Vec<(&'a str, Value)>> {
    match (&pattern.kind, value) {
        (PatternKind::Any | PatternKind::Error, _) => Some(Vec::new()),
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
        ) if name.name == *member => {
            let places = places.iter().flatten();
            let bound = places
                .zip(values)
                .filter_map(|(place, value)| {
                    Some((place.name.as_ref()?.name.as_str(), value.clone()))
                })
                .collect();
            Some(bound)
        }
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

/// What prelude function `name` gives for `values`, its arguments in order, computed as
/// the engine's evaluator computes it. `None` for a count or a value of the wrong type,
/// which the checker reports.
fn builtin(name: &str, values: &[Value]) -> Option<Value> {
    match (name, values) {
        ("len", [x]) => {
            let len = match x {
                Value::List(items) => items.len(),
                Value::Map(entries) => entries.len(),
                // §6.7's characters are Unicode scalar values.
                Value::Str(text) => text.chars().count(),
                _ => return None,
            };
            Some(Value::Int(i64::try_from(len).unwrap_or(i64::MAX)))
        }
        // An item equals `x` by `==` (§6.3), the operator the engine applies.
        ("contains", [Value::List(items), x]) => Some(Value::Bool(items.iter().any(|item| {
            apply_binary(BinaryOp::Eq, x.clone(), item.clone()) == Ok(Some(Value::Bool(true)))
        }))),
        // An enum key is its member's name, as a constant holds it.
        ("has_key", [Value::Map(entries), Value::Str(key)]) => {
            Some(Value::Bool(entries.contains_key(key)))
        }
        _ => None,
    }
}

/// "`call`() cannot run at load: it reaches …" at `span`, a call of a proc that reaches
/// `found`, which is at `at`, `daemon.afkd:12`, through the procs `chain`.
fn reaches_at_load(span: Span, call: &str, found: &Found, at: &str, chain: &[&str]) -> Diagnostic {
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
            "a proc called at load computes from its arguments, constants and env.get; run \
             {what} in a slot"
        ),
    };
    Diagnostic::error(
        span,
        format!("{call}() cannot run at load: it reaches {what} at {at}{through}"),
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

/// "sandbox cycle: …" at `span`, a call in a setting of a definition of kind `kind` whose
/// proc reads the definition back, through the definitions and procs `chain`.
fn definition_cycle(span: Span, kind: &str, chain: &[&str]) -> Diagnostic {
    Diagnostic::error(span, format!("{kind} cycle: {}", chain.join(" -> ")))
        .hint(format!("a {kind} cannot depend on itself"))
}

/// "`call`() failed at load: …" at `span`, a call of a proc that failed with `reason`.
fn failed_at_load(span: Span, call: &str, reason: &str) -> Diagnostic {
    Diagnostic::error(span, format!("{call}() failed at load: {reason}")).hint(
        "a proc called at load fails the load where it would fail a run; give what it reads \
         a fallback, or call it in a slot",
    )
}

/// "`call`() ran past the load's … steps" at `span`, the call that took the load past
/// [`MAX_LOAD_STEPS`].
fn past_the_steps(span: Span, call: &str) -> Diagnostic {
    Diagnostic::error(
        span,
        format!("{call}() ran past the load's {MAX_LOAD_STEPS} steps"),
    )
    .hint(format!(
        "the procs a load calls run at most {MAX_LOAD_STEPS} steps in all; compute less at \
         load, or call it in a slot"
    ))
}

/// "`call`() nests deeper than … at load" at `span`, a call whose procs nest past
/// [`MAX_DEPTH`].
fn nests_too_deep(span: Span, call: &str) -> Diagnostic {
    Diagnostic::error(
        span,
        format!("{call}() nests deeper than {MAX_DEPTH} at load"),
    )
    .hint(format!(
        "a proc called at load, with the procs it calls, nests calls, statements and \
             expressions at most {MAX_DEPTH} deep"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::float::Float;

    #[test]
    fn len_counts_items_entries_and_characters() {
        let list = Value::List(vec![Value::Int(1), Value::Int(2)]);
        let map = Value::Map(Entries::first_wins(vec![("a".to_owned(), Value::Nil)]));
        let text = Value::Str("日本 ✓".to_owned());
        assert_eq!(
            builtin("len", &[list]),
            Some(Value::Int(2)),
            "a list's items"
        );
        assert_eq!(
            builtin("len", &[map]),
            Some(Value::Int(1)),
            "a map's entries"
        );
        assert_eq!(
            builtin("len", &[text]),
            Some(Value::Int(4)),
            "a string's characters"
        );
        assert_eq!(
            builtin("len", &[Value::Int(3)]),
            None,
            "an int has no length"
        );
    }

    #[test]
    fn contains_compares_by_the_operator() {
        let zero = |v: f64| Value::Float(Float::new(v).unwrap());
        let floats = Value::List(vec![zero(-0.0)]);
        assert_eq!(
            builtin("contains", &[floats, zero(0.0)]),
            Some(Value::Bool(true)),
            "-0.0 == 0.0, as the operator has it"
        );
        let words = Value::List(vec![Value::Str("blog".to_owned())]);
        assert_eq!(
            builtin("contains", &[words, Value::Str("web".to_owned())]),
            Some(Value::Bool(false)),
            "no item equals it"
        );
    }

    #[test]
    fn has_key_reads_a_maps_keys() {
        let map = || {
            Value::Map(Entries::first_wins(vec![(
                "blog".to_owned(),
                Value::Int(1),
            )]))
        };
        let key = |k: &str| Value::Str(k.to_owned());
        assert_eq!(
            builtin("has_key", &[map(), key("blog")]),
            Some(Value::Bool(true)),
            "a key it holds"
        );
        assert_eq!(
            builtin("has_key", &[map(), key("web-ui")]),
            Some(Value::Bool(false)),
            "a key it lacks"
        );
    }
}
