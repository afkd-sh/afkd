//! What `afkd fmt` settles in the tree before it prints: the import order, and the
//! spellings the reference leaves to it (§6.2, §1.7, §4.10, §5.3, §4.8). A default drops a type
//! its value already gives, an identifier map key loses its quotes, an `sh("…")` assigned
//! whole becomes the `$` value that runs the same command, where no local or parameter of
//! its proc or slot is named `sh` (§12.6), a setting's list of one
//! becomes its item, a struct field `x: x` becomes `x`, and a `return` that ends a proc's
//! body becomes the value it returns, each only where the result reads back the same.
//! Nothing between a `// fmt: off` and its `// fmt: on` is touched: it prints as written.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::mem;

use super::shape;
use super::verbatim::{self, Markers};
use crate::ast::{
    AssignOp, BinaryOp, Block, Body, Comment, Decl, DeclValue, Else, Expr, ExprKind, File, ForIter,
    ForStmt, Ident, IfStmt, ImportKind, Item, MapKey, MatchStmt, ParallelBody, Param, Proc, QName,
    SettingValue, ShellLine, Slot, Stmt, StmtKind, StrKind, StrLit, StrPart, Trivia, Type,
    TypeKind, UnaryOp,
};
use crate::diag::Span;
use crate::lexer::{is_identifier, reads_back_as_a_dollar_line, Keyword};
use crate::parser::{type_like, MATCH};

/// Sorts the imports, std packages first, then packages and plugins, each by path, and
/// settles every spelling in a package file outside the lines `markers` keep. Returns where
/// each `return` it dropped was written.
pub(super) fn apply(file: &mut File, markers: &Markers) -> Vec<Span> {
    let rank = |kind: ImportKind| match kind {
        ImportKind::Std => 0,
        ImportKind::Package => 1,
        ImportKind::Plugin => 2,
    };
    file.imports
        .sort_by(|a, b| (rank(a.kind), &a.path).cmp(&(rank(b.kind), &b.path)));
    let consts: HashMap<String, Expr> = file
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Decl(decl) => match &decl.value {
                DeclValue::Const(value) => Some((decl.name.name.clone(), value.clone())),
                _ => None,
            },
            Item::Daemon(_) | Item::Test(_) => None,
        })
        .collect();
    let canon = Canon {
        consts,
        markers,
        dropped: RefCell::default(),
        sh_bound: Cell::new(false),
    };
    let kept = canon.kept(&file.items, &file.end, item_trivia);
    for (item, _) in file.items.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
        canon.item(item);
    }
    canon.dropped.into_inner()
}

/// Settles the map keys and `sh` calls of a settings file, which has no parameters,
/// outside the lines `markers` keep.
pub(super) fn apply_settings(body: &mut Body, markers: &Markers) {
    let canon = Canon {
        consts: HashMap::new(),
        markers,
        dropped: RefCell::default(),
        sh_bound: Cell::new(false),
    };
    canon.body(body);
}

struct Canon<'m> {
    /// The file's top-level constants, by name.
    consts: HashMap<String, Expr>,
    /// The file's `// fmt: off` and `// fmt: on` comments.
    markers: &'m Markers,
    /// Where each `return` dropped so far was written.
    dropped: RefCell<Vec<Span>>,
    /// Whether the proc or slot being settled binds `sh`, as a local or a parameter
    /// anywhere in it, which may shadow the prelude's: its `sh("…")` calls then stay calls.
    sh_bound: Cell<bool>,
}

impl Canon<'_> {
    /// Whether each of a container's `nodes` lies between a `// fmt: off` and its
    /// `// fmt: on`, which leaves it as it is written; `end` is the container's.
    fn kept<T>(&self, nodes: &[T], end: &Trivia, trivia: impl Fn(&T) -> &Trivia) -> Vec<bool> {
        let slots: Vec<&[Comment]> = nodes
            .iter()
            .map(|node| trivia(node).leading())
            .chain([end.leading()])
            .collect();
        self.kept_in(&slots, nodes.len())
    }

    /// [`Self::kept`] for a list's items or a map's entries, whose closer has no `end`:
    /// the comments after the last one are its own.
    fn kept_listed<T>(&self, nodes: &[T], trivia: impl Fn(&T) -> &Trivia) -> Vec<bool> {
        self.kept_in(&verbatim::list_slots(nodes, trivia), nodes.len())
    }

    /// Whether each of a container's first `nodes` nodes is kept, its `slots` read.
    fn kept_in(&self, slots: &[&[Comment]], nodes: usize) -> Vec<bool> {
        let scan = self.markers.scan(slots);
        (0..nodes).map(|node| scan.kept(node)).collect()
    }

    fn item(&self, item: &mut Item) {
        match item {
            Item::Decl(decl) => self.decl(decl),
            Item::Daemon(daemon) => self.body(&mut daemon.body),
            Item::Test(test) => {
                let outer = self.bind_sh(block_binds(&test.body, SH));
                self.block(&mut test.body);
                self.sh_bound.set(outer);
            }
        }
    }

    /// A declaration, top-level or local (§4.4). A local constant is not in
    /// [`Self::consts`], so a default naming one keeps its annotation.
    fn decl(&self, decl: &mut Decl) {
        match &mut decl.value {
            DeclValue::Const(value) => self.expr(value),
            DeclValue::Def(def) => {
                if let Some(call) = &mut def.call {
                    self.expr(call);
                }
                if let Some(body) = &mut def.body {
                    self.body(body);
                }
            }
            DeclValue::Proc(proc) => self.proc(proc),
            DeclValue::Struct(decl) => {
                let kept = self.kept(&decl.fields, &decl.end, |field| &field.trivia);
                for (field, kept) in decl.fields.iter_mut().zip(kept) {
                    if let (Some(default), false) = (&mut field.default, kept) {
                        self.expr(default);
                    }
                }
            }
            DeclValue::Schema(decl) => {
                let kept = self.kept(&decl.fields, &decl.end, |field| &field.trivia);
                for (field, kept) in decl.fields.iter_mut().zip(kept) {
                    if let (Some(default), false) = (&mut field.default, kept) {
                        self.expr(default);
                    }
                }
            }
            DeclValue::Instance(decl) => self.body(&mut decl.body),
            DeclValue::Enum(_) | DeclValue::Alias(_) => {}
        }
    }

    /// A proc, declared or written inline (§6.4).
    fn proc(&self, proc: &mut Proc) {
        let outer = self.bind_sh(proc_binds(proc, SH));
        for param in &mut proc.params {
            self.param(param);
        }
        self.block(&mut proc.body);
        // A proc of one return type returns its last expression; one of several
        // ends on `return a, b`. One that writes none, an inline proc whose type the type it
        // fits gives, keeps its `return`.
        if proc.rets.len() == 1 {
            self.drop_return(&mut proc.body);
        }
        self.sh_bound.set(outer);
    }

    /// Drops the `return` that ends `block`, the body of a proc of one return type or a
    /// block whose value that body returns, unless that statement is kept as written.
    fn drop_return(&self, block: &mut Block) {
        let kept = self.kept(&block.stmts, &block.end, |stmt| &stmt.trivia);
        if let (Some(stmt), Some(false)) = (block.stmts.last_mut(), kept.last()) {
            self.drop_tail(stmt);
        }
    }

    /// Drops `stmt`'s `return`, `stmt` being the last statement of a block whose value a
    /// proc returns: a `return value` is left as the value, and an `if`/`else` chain, a
    /// `match` or a `with` has the `return` that ends each of its blocks dropped.
    fn drop_tail(&self, stmt: &mut Stmt) {
        match &mut stmt.kind {
            StmtKind::Return(values) => {
                let [value] = values.as_mut_slice() else {
                    return;
                };
                if !reads_back_alone(value) {
                    return;
                }
                let value = mem::replace(value, Expr::new(ExprKind::Error, Span::default()));
                stmt.kind = match value.kind {
                    ExprKind::If(stmt) => StmtKind::If(*stmt),
                    ExprKind::Match(stmt) => StmtKind::Match(*stmt),
                    ExprKind::With(with) => StmtKind::With {
                        scope: with.scope,
                        body: with.body,
                    },
                    ExprKind::Jailed(jailed) => StmtKind::Jailed {
                        jail: jailed.jail,
                        body: jailed.body,
                    },
                    kind => StmtKind::Expr(Expr { kind, ..value }),
                };
                self.dropped.borrow_mut().push(stmt.span);
            }
            StmtKind::If(first) if first.ends_in_else() => {
                let mut at = first;
                loop {
                    self.drop_return(&mut at.then);
                    match &mut at.else_ {
                        Some(Else::If(next)) => at = next,
                        Some(Else::Block(block)) => break self.drop_return(block),
                        None => break,
                    }
                }
            }
            StmtKind::Match(stmt) => {
                let kept = self.kept(&stmt.arms, &stmt.end, |arm| &arm.trivia);
                for (arm, _) in stmt.arms.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
                    match &mut arm.body.kind {
                        StmtKind::Block(block) => self.drop_return(block),
                        _ => self.drop_tail(&mut arm.body),
                    }
                }
            }
            StmtKind::With { body, .. } | StmtKind::Jailed { body, .. } => self.drop_return(body),
            _ => {}
        }
    }

    fn param(&self, param: &mut Param) {
        let Some(default) = &mut param.default else {
            return;
        };
        self.expr(default);
        if let Some(ty) = &param.ty {
            let given = self.infer(default, &mut Vec::new());
            if given.is_some_and(|kind| shape::same_type(&synthesized(kind), ty)) {
                param.ty = None;
            }
        }
    }

    fn body(&self, body: &mut Body) {
        let kept = self.kept(&body.settings, &body.end, |setting| &setting.trivia);
        for (setting, _) in body.settings.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
            match &mut setting.value {
                SettingValue::Expr(value) => {
                    unwrap_one(value);
                    self.expr(value);
                }
                SettingValue::Jitter { lo, hi, .. } => {
                    self.expr(lo);
                    self.expr(hi);
                }
                SettingValue::Block(block) => {
                    let outer = self.bind_sh(block_binds(block, SH));
                    self.block(block);
                    self.sh_bound.set(outer);
                }
                SettingValue::Slot(slot) => {
                    let outer = self.bind_sh(slot_binds(slot, SH));
                    self.block(&mut slot.body);
                    self.sh_bound.set(outer);
                }
                SettingValue::Body(body) => self.body(body),
            }
        }
    }

    /// Marks `sh` bound for the proc or slot about to be settled when `binds` is set, or when
    /// the one around it is marked already. Returns the mark before, for the caller to
    /// restore once it is settled.
    fn bind_sh(&self, binds: bool) -> bool {
        let outer = self.sh_bound.get();
        self.sh_bound.set(outer || binds);
        outer
    }

    fn block(&self, block: &mut Block) {
        let kept = self.kept(&block.stmts, &block.end, |stmt| &stmt.trivia);
        for (stmt, _) in block.stmts.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
            self.stmt(stmt);
        }
    }

    fn stmt(&self, stmt: &mut Stmt) {
        match &mut stmt.kind {
            StmtKind::Let { value, .. }
            | StmtKind::LetMany { value, .. }
            | StmtKind::Expr(value) => self.expr(value),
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
            StmtKind::Parallel { max, body } => self.parallel(max.as_mut(), body),
            StmtKind::With { scope, body } => {
                self.expr(scope);
                self.block(body);
            }
            StmtKind::Jailed { jail, body } => {
                self.expr(jail);
                self.block(body);
            }
            StmtKind::Return(values) => {
                for value in values {
                    self.expr(value);
                }
            }
            StmtKind::Block(block) => self.block(block),
            StmtKind::Decl(decl) => self.decl(decl),
            StmtKind::Break | StmtKind::Continue | StmtKind::Shell(_) => {}
        }
        if !self.sh_bound.get() {
            dollar(stmt);
        }
    }

    fn if_stmt(&self, stmt: &mut IfStmt) {
        let mut at = stmt;
        loop {
            self.expr(&mut at.cond);
            self.block(&mut at.then);
            match &mut at.else_ {
                Some(Else::If(next)) => at = next,
                Some(Else::Block(block)) => break self.block(block),
                None => break,
            }
        }
    }

    fn match_stmt(&self, stmt: &mut MatchStmt) {
        self.expr(&mut stmt.value);
        let kept = self.kept(&stmt.arms, &stmt.end, |arm| &arm.trivia);
        for (arm, _) in stmt.arms.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
            if let Some(guard) = &mut arm.guard {
                self.expr(guard);
            }
            self.stmt(&mut arm.body);
        }
    }

    /// A `parallel`, a statement or a value: `max`, then the branches or the loop.
    fn parallel(&self, max: Option<&mut Expr>, body: &mut ParallelBody) {
        if let Some(max) = max {
            self.expr(max);
        }
        match body {
            ParallelBody::Block(block) => self.block(block),
            ParallelBody::For(stmt) => self.for_stmt(stmt),
        }
    }

    fn for_stmt(&self, stmt: &mut ForStmt) {
        match &mut stmt.head.iter {
            ForIter::Expr(value) => self.expr(value),
            ForIter::Range { lo, hi } => {
                self.expr(lo);
                self.expr(hi);
            }
        }
        self.block(&mut stmt.body);
    }

    fn expr(&self, expr: &mut Expr) {
        match &mut expr.kind {
            ExprKind::List(items) => {
                let kept = self.kept_listed(items, |item| &item.trivia);
                for (item, _) in items.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
                    self.expr(item);
                }
            }
            ExprKind::Map(entries) => {
                let kept = self.kept_listed(entries, |entry| &entry.trivia);
                for (entry, _) in entries.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
                    unquote(&mut entry.key);
                    self.expr(&mut entry.value);
                }
            }
            ExprKind::StructLit { name, fields, .. } => {
                // A `{` after a name that is not type-like opens a literal only on a written
                // first field, so that one keeps its value.
                let alone_first = name
                    .segments
                    .last()
                    .is_some_and(|last| type_like(&last.name));
                for (i, field) in fields.iter_mut().enumerate() {
                    self.expr(&mut field.value);
                    // `x: x` fills the field from the name in scope, which `x` alone says.
                    field.short = (i > 0 || alone_first)
                        && field.value.trivia.is_empty()
                        && matches!(&field.value.kind, ExprKind::Name(value) if *value == field.name.name);
                }
            }
            ExprKind::Paren(inner) | ExprKind::Ask(inner) => self.expr(inner),
            ExprKind::Unary { operand, .. } => self.expr(operand),
            ExprKind::Binary { lhs, rhs, .. } => {
                self.expr(lhs);
                self.expr(rhs);
            }
            ExprKind::Field { base, .. } => self.expr(base),
            ExprKind::Index { base, index } => {
                self.expr(base);
                self.expr(index);
            }
            ExprKind::Call { callee, args } => {
                self.expr(callee);
                for arg in args {
                    self.expr(&mut arg.value);
                }
            }
            ExprKind::If(stmt) => self.if_stmt(stmt),
            ExprKind::Match(stmt) => self.match_stmt(stmt),
            ExprKind::With(with) => {
                self.expr(&mut with.scope);
                self.block(&mut with.body);
            }
            ExprKind::Jailed(jailed) => {
                self.expr(&mut jailed.jail);
                self.block(&mut jailed.body);
            }
            ExprKind::Parallel(parallel) => {
                self.parallel(parallel.max.as_mut(), &mut parallel.body);
            }
            ExprKind::Proc(proc) => self.proc(proc),
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Duration { .. }
            | ExprKind::Str(_)
            | ExprKind::Shell(_)
            | ExprKind::Bool(_)
            | ExprKind::Nil
            | ExprKind::SelfRef
            | ExprKind::Name(_)
            | ExprKind::Type(_)
            | ExprKind::Types(_)
            | ExprKind::Error => {}
        }
    }

    /// The type `expr` has by its syntax alone, or through a constant of this file;
    /// `seen` holds the constants being inferred, so a cycle infers nothing.
    fn infer(&self, expr: &Expr, seen: &mut Vec<String>) -> Option<TypeKind> {
        Some(match &expr.kind {
            ExprKind::Int(_) => TypeKind::Int,
            ExprKind::Float(_) => TypeKind::Float,
            ExprKind::Duration { .. } => TypeKind::Duration,
            ExprKind::Str(_) => TypeKind::String,
            ExprKind::Bool(_)
            | ExprKind::Unary {
                op: UnaryOp::Not, ..
            } => TypeKind::Bool,
            ExprKind::Paren(inner) => self.infer(inner, seen)?,
            ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => self.infer(operand, seen)?,
            ExprKind::StructLit { name, .. } => TypeKind::Named(QName {
                segments: name
                    .segments
                    .iter()
                    .map(|segment| Ident {
                        name: segment.name.clone(),
                        span: Span::default(),
                    })
                    .collect(),
                span: Span::default(),
            }),
            ExprKind::List(items) => {
                TypeKind::List(Box::new(synthesized(self.one_type(items.iter(), seen)?)))
            }
            // A literal's keys are names, so it is keyed by `str` (§5.1).
            ExprKind::Map(entries) => TypeKind::Map(
                Box::new(synthesized(TypeKind::String)),
                Box::new(synthesized(
                    self.one_type(entries.iter().map(|e| &e.value), seen)?,
                )),
            ),
            ExprKind::Binary { op, lhs, rhs, .. } => match op {
                BinaryOp::Or | BinaryOp::And => TypeKind::Bool,
                op if op.is_comparison() => TypeKind::Bool,
                // The left side is a `T?`, which no syntax alone gives; the right side's
                // `T` is the result's.
                BinaryOp::Coalesce => self.infer(rhs, seen)?,
                _ => self.one_type([&**lhs, &**rhs].into_iter(), seen)?,
            },
            ExprKind::Name(name) => {
                let value = self.consts.get(name)?;
                if seen.contains(name) {
                    return None;
                }
                seen.push(name.clone());
                let ty = self.infer(value, seen);
                seen.pop();
                ty?
            }
            _ => return None,
        })
    }

    /// The one type every expression infers to; none for no expressions, two types, or
    /// only `fail(…)`s, which take the others' type.
    fn one_type<'e>(
        &self,
        exprs: impl Iterator<Item = &'e Expr>,
        seen: &mut Vec<String>,
    ) -> Option<TypeKind> {
        let mut exprs = exprs.filter(|expr| expr.fail_call().is_none());
        let first = self.infer(exprs.next()?, seen)?;
        for expr in exprs {
            if self.infer(expr, seen)? != first {
                return None;
            }
        }
        Some(first)
    }
}

fn item_trivia(item: &Item) -> &Trivia {
    match item {
        Item::Decl(decl) => &decl.trivia,
        Item::Daemon(daemon) => &daemon.trivia,
        Item::Test(test) => &test.trivia,
    }
}

/// The prelude function [`dollar`] rewrites a call of.
const SH: &str = "sh";

/// Whether `proc` binds `name`: a parameter, or a local, loop variable or match binding in
/// a default or anywhere in its body, the blocks of an `if`, `match` or `with` value and
/// its local definitions included.
fn proc_binds(proc: &Proc, name: &str) -> bool {
    proc.params.iter().any(|param| {
        param.name.name == name || param.default.as_ref().is_some_and(|d| expr_binds(d, name))
    }) || block_binds(&proc.body, name)
}

/// Whether `slot` binds `name`, as [`proc_binds`] reads a proc.
fn slot_binds(slot: &Slot, name: &str) -> bool {
    slot.params.iter().any(|param| param.name.name == name) || block_binds(&slot.body, name)
}

/// Whether any statement of `block` binds `name`, as [`proc_binds`] reads a proc's body.
fn block_binds(block: &Block, name: &str) -> bool {
    block.stmts.iter().any(|stmt| stmt_binds(stmt, name))
}

/// Whether `stmt` binds `name`, itself or in its blocks, its expressions or the local
/// definition it declares.
fn stmt_binds(stmt: &Stmt, name: &str) -> bool {
    let own = match &stmt.kind {
        StmtKind::Let { name: bound, .. } => bound.name == name,
        StmtKind::LetMany { names, .. } => names.iter().any(|bound| bound.name.name == name),
        StmtKind::If(stmt) => if_binds(stmt, name),
        StmtKind::Match(stmt) => match_binds(stmt, name),
        StmtKind::For(stmt) => for_binds(stmt, name),
        StmtKind::Parallel { body, .. } => parallel_binds(body, name),
        StmtKind::With { body, .. } | StmtKind::Jailed { body, .. } | StmtKind::Block(body) => {
            block_binds(body, name)
        }
        StmtKind::Decl(decl) => decl_binds(decl, name),
        StmtKind::Assign { .. }
        | StmtKind::AssignMany { .. }
        | StmtKind::Return(_)
        | StmtKind::Break
        | StmtKind::Continue
        | StmtKind::Shell(_)
        | StmtKind::Expr(_) => false,
    };
    own || stmt.exprs().into_iter().any(|expr| expr_binds(expr, name))
}

/// Whether `expr` binds `name` in the blocks of an `if`, `match` or `with` value in it.
fn expr_binds(expr: &Expr, name: &str) -> bool {
    let own = match &expr.kind {
        ExprKind::If(stmt) => if_binds(stmt, name),
        ExprKind::Match(stmt) => match_binds(stmt, name),
        ExprKind::With(with) => block_binds(&with.body, name),
        ExprKind::Jailed(jailed) => block_binds(&jailed.body, name),
        ExprKind::Parallel(parallel) => parallel_binds(&parallel.body, name),
        ExprKind::Proc(proc) => proc_binds(proc, name),
        _ => false,
    };
    own || expr
        .subexprs()
        .into_iter()
        .any(|inner| expr_binds(inner, name))
}

/// Whether the branches of a `parallel`, a statement or a value, bind `name`.
fn parallel_binds(body: &ParallelBody, name: &str) -> bool {
    match body {
        ParallelBody::Block(block) => block_binds(block, name),
        ParallelBody::For(stmt) => for_binds(stmt, name),
    }
}

/// Whether a block of an `if` chain binds `name`; its conditions are its statement's or
/// value's expressions.
fn if_binds(stmt: &IfStmt, name: &str) -> bool {
    let mut at = stmt;
    loop {
        if block_binds(&at.then, name) {
            return true;
        }
        match &at.else_ {
            Some(Else::If(next)) => at = next,
            Some(Else::Block(block)) => return block_binds(block, name),
            None => return false,
        }
    }
}

/// Whether an arm of a `match` binds `name`, by its pattern or its statement.
fn match_binds(stmt: &MatchStmt, name: &str) -> bool {
    stmt.arms.iter().enumerate().any(|(index, arm)| {
        stmt.may_bind(index).iter().any(|bound| bound.name == name)
            || arm
                .guard
                .as_ref()
                .is_some_and(|guard| expr_binds(guard, name))
            || stmt_binds(&arm.body, name)
    })
}

/// Whether a `for` binds `name`, as a loop variable or in its body.
fn for_binds(stmt: &ForStmt, name: &str) -> bool {
    stmt.head.binds.iter().any(|bound| bound.name == name) || block_binds(&stmt.body, name)
}

/// Whether local definition `decl` binds `name` in what [`Canon::decl`] settles of it.
fn decl_binds(decl: &Decl, name: &str) -> bool {
    match &decl.value {
        DeclValue::Const(value) => expr_binds(value, name),
        DeclValue::Def(def) => {
            def.call
                .as_deref()
                .is_some_and(|call| expr_binds(call, name))
                || def.body.as_ref().is_some_and(|body| body_binds(body, name))
        }
        DeclValue::Proc(proc) => proc_binds(proc, name),
        DeclValue::Struct(decl) => decl
            .fields
            .iter()
            .filter_map(|field| field.default.as_ref())
            .any(|default| expr_binds(default, name)),
        DeclValue::Schema(decl) => decl
            .fields
            .iter()
            .filter_map(|field| field.default.as_ref())
            .any(|default| expr_binds(default, name)),
        DeclValue::Instance(decl) => body_binds(&decl.body, name),
        DeclValue::Enum(_) | DeclValue::Alias(_) => false,
    }
}

/// Whether a setting of `body` binds `name`, in a value, a slot or a nested body.
fn body_binds(body: &Body, name: &str) -> bool {
    body.settings.iter().any(|setting| match &setting.value {
        SettingValue::Expr(value) => expr_binds(value, name),
        SettingValue::Jitter { lo, hi, .. } => expr_binds(lo, name) || expr_binds(hi, name),
        SettingValue::Block(block) => block_binds(block, name),
        SettingValue::Slot(slot) => slot_binds(slot, name),
        SettingValue::Body(body) => body_binds(body, name),
    })
}

/// A type the source did not write, so it has no span.
fn synthesized(kind: TypeKind) -> Type {
    Type {
        kind,
        span: Span::default(),
    }
}

/// Rewrites an `sh("…")` call that is the whole right side of a `:=`, `=` or `return`
/// into the `$` command that runs the same. A bare statement stays a call, since a `$`
/// line fails the run where the call does not (§7.9).
fn dollar(stmt: &mut Stmt) {
    let value = match &mut stmt.kind {
        StmtKind::Let { value, .. }
        | StmtKind::Assign {
            op: AssignOp::Set,
            value,
            ..
        } => value,
        StmtKind::Return(values) if values.len() == 1 => &mut values[0],
        _ => return,
    };
    let Some(command) = command(value) else {
        return;
    };
    // The command holds no `#{…}`, so there is no quote to keep.
    let line = ShellLine {
        opts: Vec::new(),
        command,
        quotes: Vec::new(),
    };
    *value = Expr::new(ExprKind::Shell(line), value.span);
    stmt.trivia.lead_trailing();
}

/// The `$` command an `sh("…")` call runs as written: one positional plain `"…"`
/// argument, not piped in, no comment anywhere in the call, and text a `$` line spells
/// the same.
fn command(expr: &Expr) -> Option<StrLit> {
    let ExprKind::Call { callee, args } = &expr.kind else {
        return None;
    };
    let [arg] = args.as_slice() else {
        return None;
    };
    if arg.pipe.is_some() {
        return None;
    }
    let ExprKind::Str(lit) = &arg.value.kind else {
        return None;
    };
    let quiet = [&expr.trivia, &callee.trivia, &arg.trivia, &arg.value.trivia]
        .into_iter()
        .all(Trivia::is_empty);
    if !quiet
        || !matches!(&callee.kind, ExprKind::Name(name) if name == "sh")
        || arg.name.is_some()
        || lit.kind != StrKind::Quoted
    {
        return None;
    }
    let text = lit.plain().filter(|text| fits_a_dollar_line(text))?;
    // A `$` line the source did not write, so it has no span.
    Some(StrLit {
        kind: StrKind::Shell,
        parts: vec![StrPart::Text(text)],
        span: Span::default(),
    })
}

/// Whether a `$` line written as `$ {text}` reads back as exactly `text`.
fn fits_a_dollar_line(text: &str) -> bool {
    reads_back_as_a_dollar_line(text)
        // A `$` line interpolates `#{`; the call keeps a literal one as it is written.
        && !text.contains("#{")
}

/// Whether `value`, returned by a `return` that ends a proc's body, reads back as the
/// same value written alone as the statement: not a `$` command, which as a statement
/// fails the run (§7.11), not one with a comment of its own, and not one whose first
/// word starts another statement: a map's `{` a block, an `if`, `match`, `with` or
/// `parallel` that is only its left side that statement, and a name `match` a match. A
/// `parallel` alone is not dropped either, for as a statement it gives no value. A piped
/// call's first
/// word is its piped value's.
fn reads_back_alone(value: &Expr) -> bool {
    // A `parallel` that starts a line is a statement that gives nothing (§4.11).
    if !value.trivia.is_empty() || matches!(value.kind, ExprKind::Shell(_) | ExprKind::Parallel(_))
    {
        return false;
    }
    if matches!(
        value.kind,
        ExprKind::If(_) | ExprKind::Match(_) | ExprKind::With(_) | ExprKind::Jailed(_)
    ) {
        return true;
    }
    let mut first = value;
    loop {
        first = match &first.kind {
            ExprKind::Call { args, .. } if first.is_piped_call() => &args[0].value,
            ExprKind::Binary { lhs: inner, .. }
            | ExprKind::Field { base: inner, .. }
            | ExprKind::Index { base: inner, .. }
            | ExprKind::Call { callee: inner, .. } => inner,
            ExprKind::Map(_)
            | ExprKind::If(_)
            | ExprKind::Match(_)
            | ExprKind::With(_)
            | ExprKind::Jailed(_)
            | ExprKind::Parallel(_) => {
                return false;
            }
            ExprKind::Name(name) => return name != MATCH,
            _ => return true,
        };
    }
}

/// Unquotes a quoted key that a bare identifier spells the same.
fn unquote(key: &mut MapKey) {
    if key.quoted && is_identifier(&key.name) && Keyword::from_word(&key.name).is_none() {
        key.quoted = false;
    }
}

/// A setting's list of one item, `value`, as the item, unless the item is a list or a
/// map or a comment is on either.
fn unwrap_one(value: &mut Expr) {
    let ExprKind::List(items) = &mut value.kind else {
        return;
    };
    let [item] = items.as_mut_slice() else {
        return;
    };
    if value.trivia.is_empty()
        && item.trivia.is_empty()
        && !matches!(item.kind, ExprKind::List(_) | ExprKind::Map(_))
    {
        *value = items.pop().expect("the list holds one item");
    }
}
