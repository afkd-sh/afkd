//! A walk over every proc, code slot and type a file writes, in source order, for the lint
//! rules that read a proc's shape: `too-many-positionals`, `too-many-returns` and
//! `too-many-lines`. A
//! [`ProcVisitor`] is handed each declared proc, top-level or local, each slot written in
//! place and each type written where a name takes one, and [`walk`] goes on into each body
//! itself, so a proc nested in another is visited too.

use crate::ast::{
    AliasDecl, Block, Body, Decl, DeclValue, Else, Expr, ExprKind, File, Ident, IfStmt, Item,
    MatchStmt, ParallelBody, Proc, SettingValue, Slot, Stmt, StmtKind, Type,
};

/// What a lint rule reads off each proc, slot and type [`walk`] reaches. Each method does
/// nothing unless the rule overrides it.
pub(crate) trait ProcVisitor {
    /// A declared proc, named `name`. Its parameters' and return types are visited after it,
    /// then its body.
    fn proc(&mut self, _name: &Ident, _proc: &Proc) {}

    /// A type alias, `Name :: …`, named `name`. Its type is visited after it, as the type of
    /// `name`.
    fn alias(&mut self, _name: &Ident, _alias: &AliasDecl) {}

    /// A code slot written in place under the key `key`. Its body is visited after it; its
    /// parameters are its kind's or its struct's, so their types are not.
    fn slot(&mut self, _key: &Ident, _slot: &Slot) {}

    /// A type written in the config, with the name it is the type of where it has one: a
    /// parameter's, a field's, an alias's or a local's. A return type, a def's and a type
    /// passed as a call's argument have none. The types nested in it are the visitor's to walk.
    fn ty(&mut self, _ty: &Type, _name: Option<&Ident>) {}
}

/// Hands `visitor` every proc, slot and type in `file`, in source order.
pub(crate) fn walk(file: &File, visitor: &mut impl ProcVisitor) {
    for item in &file.items {
        match item {
            Item::Decl(decl) => decl_procs(visitor, decl),
            Item::Daemon(daemon) => body_procs(visitor, &daemon.body),
            Item::Test(test) => block_procs(visitor, &test.body),
        }
    }
}

/// The procs and types of a declaration, top-level or local (§4.4).
fn decl_procs(visitor: &mut impl ProcVisitor, decl: &Decl) {
    match &decl.value {
        DeclValue::Proc(proc) => {
            visitor.proc(&decl.name, proc);
            for param in &proc.params {
                if let Some(ty) = &param.ty {
                    visitor.ty(ty, Some(&param.name));
                }
            }
            for ret in &proc.rets {
                visitor.ty(ret, None);
            }
            block_procs(visitor, &proc.body);
        }
        DeclValue::Alias(alias) => {
            visitor.alias(&decl.name, alias);
            visitor.ty(&alias.ty, Some(&decl.name));
        }
        DeclValue::Struct(decl) => {
            for field in &decl.fields {
                if let Some(ty) = &field.ty {
                    visitor.ty(ty, Some(&field.name));
                }
            }
        }
        DeclValue::Def(def) => {
            if let Some(ret) = &def.ret {
                visitor.ty(ret, None);
            }
            if let Some(body) = &def.body {
                body_procs(visitor, body);
            }
        }
        DeclValue::StructBody(decl) => body_procs(visitor, &decl.body),
        DeclValue::Const(value) => expr_procs(visitor, value),
        DeclValue::Enum(_) => {}
    }
}

/// The procs in a body's settings: each slot written in place, then what its block holds.
fn body_procs(visitor: &mut impl ProcVisitor, body: &Body) {
    for setting in &body.settings {
        match &setting.value {
            SettingValue::Slot(slot) => {
                visitor.slot(&setting.key, slot);
                block_procs(visitor, &slot.body);
            }
            SettingValue::Block(block) => block_procs(visitor, block),
            SettingValue::Body(body) => body_procs(visitor, body),
            SettingValue::Expr(value) => expr_procs(visitor, value),
            SettingValue::Jitter { .. } => {}
        }
    }
}

fn block_procs(visitor: &mut impl ProcVisitor, block: &Block) {
    for stmt in &block.stmts {
        stmt_procs(visitor, stmt);
    }
}

fn stmt_procs(visitor: &mut impl ProcVisitor, stmt: &Stmt) {
    for value in stmt.exprs() {
        expr_procs(visitor, value);
    }
    match &stmt.kind {
        StmtKind::If(stmt) => if_procs(visitor, stmt),
        StmtKind::Match(stmt) => match_procs(visitor, stmt),
        StmtKind::Let {
            name, ty: Some(ty), ..
        } => visitor.ty(ty, Some(name)),
        StmtKind::For(stmt) => block_procs(visitor, &stmt.body),
        StmtKind::Parallel { body, .. } => parallel_procs(visitor, body),
        StmtKind::With { body: block, .. }
        | StmtKind::Jailed { body: block, .. }
        | StmtKind::Block(block) => block_procs(visitor, block),
        StmtKind::Decl(decl) => decl_procs(visitor, decl),
        StmtKind::Let { .. }
        | StmtKind::LetMany { .. }
        | StmtKind::Assign { .. }
        | StmtKind::AssignMany { .. }
        | StmtKind::Return(_)
        | StmtKind::Break
        | StmtKind::Continue
        | StmtKind::Expr(_)
        | StmtKind::Shell(_) => {}
    }
}

/// The procs in the branches of a `parallel`, a statement or a value.
fn parallel_procs(visitor: &mut impl ProcVisitor, body: &ParallelBody) {
    match body {
        ParallelBody::Block(block) => block_procs(visitor, block),
        ParallelBody::For(stmt) => block_procs(visitor, &stmt.body),
    }
}

/// The procs in the blocks of each `if`, `match` or `with` value in `expr`, and the types
/// written as a call's argument.
fn expr_procs(visitor: &mut impl ProcVisitor, expr: &Expr) {
    match &expr.kind {
        ExprKind::If(stmt) => if_procs(visitor, stmt),
        ExprKind::Match(stmt) => match_procs(visitor, stmt),
        ExprKind::With(with) => block_procs(visitor, &with.body),
        ExprKind::Jailed(jailed) => block_procs(visitor, &jailed.body),
        ExprKind::Parallel(parallel) => parallel_procs(visitor, &parallel.body),
        // A proc written inline has no name for `visitor.proc`, but its types and its body
        // are read as a declared proc's are.
        ExprKind::Proc(proc) => {
            for param in &proc.params {
                if let Some(ty) = &param.ty {
                    visitor.ty(ty, Some(&param.name));
                }
            }
            for ret in &proc.rets {
                visitor.ty(ret, None);
            }
            block_procs(visitor, &proc.body);
        }
        ExprKind::Type(ty) => visitor.ty(ty, None),
        _ => {}
    }
    for inner in expr.subexprs() {
        expr_procs(visitor, inner);
    }
}

fn match_procs(visitor: &mut impl ProcVisitor, stmt: &MatchStmt) {
    for arm in &stmt.arms {
        if let Some(guard) = &arm.guard {
            expr_procs(visitor, guard);
        }
        stmt_procs(visitor, &arm.body);
    }
}

fn if_procs(visitor: &mut impl ProcVisitor, stmt: &IfStmt) {
    block_procs(visitor, &stmt.then);
    match &stmt.else_ {
        Some(Else::If(next)) => if_procs(visitor, next),
        Some(Else::Block(block)) => block_procs(visitor, block),
        None => {}
    }
}
