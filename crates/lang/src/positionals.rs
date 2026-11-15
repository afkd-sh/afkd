//! The `too-many-positionals` lint (lang-v2 §18.3): a proc, or a proc type, that a config
//! writes takes at most [`MAX_POSITIONALS`] positional parameters, since a call names none of
//! them (§8.1). A `~` parameter is never counted, and a defaulted positional one is. A proc
//! type is counted as a proc is, so a proc that fits a proc type fits the rule too.
//!
//! A slot written in place is its kind's or its schema's, which sets its signature, so its
//! parameters are not counted. A named proc a slot names is the config's own, and is.

use crate::ast::{
    Block, Body, Decl, DeclValue, Else, Expr, ExprKind, File, Ident, IfStmt, Item, MatchStmt,
    ParallelBody, SettingValue, Stmt, StmtKind, Type, TypeKind,
};
use crate::diag::{Diagnostic, Lint, Span};

/// The most positional parameters a proc or a proc type takes, as `slice(xs, start, end)`
/// does. Past that, a call's order is a guess.
const MAX_POSITIONALS: usize = 3;

/// Every proc and proc type in `file` that takes more than [`MAX_POSITIONALS`] positional
/// parameters, in source order. A proc's finding is at its name, and a proc type's at the
/// name it is the type of: an alias's, a parameter's, a field's or a local's.
#[must_use]
pub(crate) fn check(file: &File) -> Vec<Diagnostic> {
    let mut found = Vec::new();
    for item in &file.items {
        match item {
            Item::Decl(decl) => decl_procs(&mut found, decl),
            Item::Daemon(daemon) => body_procs(&mut found, &daemon.body),
        }
    }
    found
}

/// The procs and proc types of a declaration, top-level or local (§4.4).
fn decl_procs(found: &mut Vec<Diagnostic>, decl: &Decl) {
    match &decl.value {
        DeclValue::Proc(proc) => {
            let positionals = proc
                .params
                .iter()
                .filter(|p| p.named_only.is_none())
                .count();
            if positionals > MAX_POSITIONALS {
                too_many(found, &named(&decl.name), positionals, decl.name.span);
            }
            for param in &proc.params {
                if let Some(ty) = &param.ty {
                    type_procs(found, ty, Some(&param.name));
                }
            }
            for ret in &proc.rets {
                type_procs(found, ret, None);
            }
            block_procs(found, &proc.body);
        }
        DeclValue::Alias(alias) => type_procs(found, &alias.ty, Some(&decl.name)),
        DeclValue::Struct(decl) => {
            for field in &decl.fields {
                if let Some(ty) = &field.ty {
                    type_procs(found, ty, Some(&field.name));
                }
            }
        }
        DeclValue::Schema(decl) => {
            for field in &decl.fields {
                if let Some(ty) = &field.ty {
                    type_procs(found, ty, Some(&field.name));
                }
            }
        }
        DeclValue::Def(def) => {
            if let Some(ret) = &def.ret {
                type_procs(found, ret, None);
            }
            if let Some(body) = &def.body {
                body_procs(found, body);
            }
        }
        DeclValue::Instance(decl) => body_procs(found, &decl.body),
        DeclValue::Const(value) => expr_procs(found, value),
        DeclValue::Enum(_) => {}
    }
}

/// The proc types in `ty`, which is the type of `name` where it has one. A `?` keeps the
/// name, and a type nested in a list, a map, a result or a type argument has none.
fn type_procs(found: &mut Vec<Diagnostic>, ty: &Type, name: Option<&Ident>) {
    match &ty.kind {
        TypeKind::Optional(inner) => type_procs(found, inner, name),
        TypeKind::List(inner) | TypeKind::Map(inner) => type_procs(found, inner, None),
        TypeKind::Result(value, error) => {
            type_procs(found, value, None);
            type_procs(found, error, None);
        }
        TypeKind::Applied { args, .. } => {
            for arg in args {
                type_procs(found, arg, None);
            }
        }
        TypeKind::Proc(sig) => {
            let positionals = sig.params.iter().filter(|p| p.named_only.is_none()).count();
            if positionals > MAX_POSITIONALS {
                // One with no name is pointed at where it starts.
                let (subject, span) = match name {
                    Some(ident) => (named(ident), ident.span),
                    None => (
                        "a proc type".to_owned(),
                        Span::new(ty.span.start, ty.span.start),
                    ),
                };
                too_many(found, &subject, positionals, span);
            }
            for param in &sig.params {
                if let Some(ty) = &param.ty {
                    type_procs(found, ty, Some(&param.name));
                }
            }
            for ret in &sig.rets {
                type_procs(found, ret, None);
            }
        }
        TypeKind::Int
        | TypeKind::Float
        | TypeKind::Bool
        | TypeKind::String
        | TypeKind::Duration
        | TypeKind::Named(_)
        | TypeKind::Never
        | TypeKind::Nil
        | TypeKind::Error => {}
    }
}

/// The procs in a body's settings. A slot written in place has the signature its kind or
/// its schema sets, so only its block is walked.
fn body_procs(found: &mut Vec<Diagnostic>, body: &Body) {
    for setting in &body.settings {
        match &setting.value {
            SettingValue::Slot(slot) => block_procs(found, &slot.body),
            SettingValue::Block(block) => block_procs(found, block),
            SettingValue::Body(body) => body_procs(found, body),
            SettingValue::Expr(value) => expr_procs(found, value),
            SettingValue::Jitter { .. } => {}
        }
    }
}

fn block_procs(found: &mut Vec<Diagnostic>, block: &Block) {
    for stmt in &block.stmts {
        stmt_procs(found, stmt);
    }
}

fn stmt_procs(found: &mut Vec<Diagnostic>, stmt: &Stmt) {
    for value in stmt.exprs() {
        expr_procs(found, value);
    }
    match &stmt.kind {
        StmtKind::If(stmt) => if_procs(found, stmt),
        StmtKind::Match(stmt) => match_procs(found, stmt),
        StmtKind::Let {
            name, ty: Some(ty), ..
        } => type_procs(found, ty, Some(name)),
        StmtKind::For(stmt) => block_procs(found, &stmt.body),
        StmtKind::Parallel {
            body: ParallelBody::For(stmt),
            ..
        } => block_procs(found, &stmt.body),
        StmtKind::Parallel {
            body: ParallelBody::Block(block),
            ..
        }
        | StmtKind::With { body: block, .. }
        | StmtKind::Block(block) => block_procs(found, block),
        StmtKind::Decl(decl) => decl_procs(found, decl),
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

/// The procs in the blocks of each `if`, `match` or `with` value in `expr`, and the proc
/// types written as a call's argument.
fn expr_procs(found: &mut Vec<Diagnostic>, expr: &Expr) {
    match &expr.kind {
        ExprKind::If(stmt) => if_procs(found, stmt),
        ExprKind::Match(stmt) => match_procs(found, stmt),
        ExprKind::With(with) => block_procs(found, &with.body),
        ExprKind::Type(ty) => type_procs(found, ty, None),
        _ => {}
    }
    for inner in expr.subexprs() {
        expr_procs(found, inner);
    }
}

fn match_procs(found: &mut Vec<Diagnostic>, stmt: &MatchStmt) {
    for arm in &stmt.arms {
        stmt_procs(found, &arm.body);
    }
}

fn if_procs(found: &mut Vec<Diagnostic>, stmt: &IfStmt) {
    block_procs(found, &stmt.then);
    match &stmt.else_ {
        Some(Else::If(next)) => if_procs(found, next),
        Some(Else::Block(block)) => block_procs(found, block),
        None => {}
    }
}

/// A name as a finding's subject writes it: `` `ship` ``.
fn named(ident: &Ident) -> String {
    format!("`{}`", ident.name)
}

/// `<subject> takes <n> positional parameters, and at most 3 read at a call`. A proc used as
/// a value would need a default for each `~` parameter, so the hint offers a struct too.
fn too_many(found: &mut Vec<Diagnostic>, subject: &str, positionals: usize, span: Span) {
    found.push(
        Diagnostic::warning(
            Lint::TooManyPositionals,
            span,
            format!(
                "{subject} takes {positionals} positional parameters, and at most \
                 {MAX_POSITIONALS} read at a call"
            ),
        )
        .hint("make the rest named-only with ~, or pass them as one struct"),
    );
}
