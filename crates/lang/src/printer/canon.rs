//! What `afkd fmt` settles in the tree itself before it prints: the order of the
//! imports, packages then plugins, each sorted by path, and the two spellings lang-v2
//! leaves to it (§8.1, §2.6):
//! - a parameter default prints as `name := value`, so `name: T = value` loses its type,
//!   when the value's own syntax, or a constant declared at the top level of the same
//!   file, gives exactly `T`. An annotation that says more than the value stays: an
//!   enum's `.member` or `Name.member` default, an empty list or map, an int under
//!   `float`, or a type only the checker knows (a constant of another file, `env.*`),
//!   which one file does not have. A `name := value` is never given a type;
//! - a quoted map key that is a plain identifier prints unquoted. A keyword is not one:
//!   it lexes as the keyword, which no map key may be.
//!
//! The interpolations of strings print as written, so nothing inside one is rewritten.

use std::collections::HashMap;

use super::shape;
use crate::ast::{
    BinaryOp, Block, Body, DeclValue, Else, Expr, ExprKind, File, ForIter, ForStmt, Ident,
    ImportKind, Item, MapKey, ParallelBody, Param, QName, SettingValue, Stmt, StmtKind, Type,
    TypeKind, UnaryOp,
};
use crate::diag::Span;
use crate::lexer::{is_identifier, Keyword};

/// Sorts the imports and settles both spellings in a package file.
pub(super) fn apply(file: &mut File) {
    file.imports.sort_by(|a, b| {
        (a.kind == ImportKind::Plugin, &a.path).cmp(&(b.kind == ImportKind::Plugin, &b.path))
    });
    let consts: HashMap<String, Expr> = file
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Decl(decl) if decl.name.index.is_none() => match &decl.value {
                DeclValue::Const(value) => Some((decl.name.ident.name.clone(), value.clone())),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let canon = Canon { consts };
    for item in &mut file.items {
        canon.item(item);
    }
}

/// Settles the map keys of a settings file, which has no parameters.
pub(super) fn apply_settings(body: &mut Body) {
    let canon = Canon {
        consts: HashMap::new(),
    };
    canon.body(body);
}

struct Canon {
    /// The file's top-level constants, by name.
    consts: HashMap<String, Expr>,
}

impl Canon {
    fn item(&self, item: &mut Item) {
        match item {
            Item::Decl(decl) => {
                if let Some(index) = &mut decl.name.index {
                    self.expr(index);
                }
                match &mut decl.value {
                    DeclValue::Const(value) => self.expr(value),
                    DeclValue::Def(def) => {
                        if let Some(body) = &mut def.body {
                            self.body(body);
                        }
                    }
                    DeclValue::Proc(proc) => {
                        for param in &mut proc.params {
                            self.param(param);
                        }
                        self.block(&mut proc.body);
                    }
                    DeclValue::Struct(_) | DeclValue::Enum(_) => {}
                }
            }
            Item::For(tfor) => {
                self.for_iter(&mut tfor.head.iter);
                for item in &mut tfor.items {
                    self.item(item);
                }
            }
            Item::Daemon(daemon) => self.body(&mut daemon.body),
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
        for setting in &mut body.settings {
            match &mut setting.value {
                SettingValue::Expr(value) => self.expr(value),
                SettingValue::Jitter { lo, hi, .. } => {
                    self.expr(lo);
                    self.expr(hi);
                }
                SettingValue::Block(block) => self.block(block),
                SettingValue::Slot(slot) => self.block(&mut slot.body),
                SettingValue::Body(body) => self.body(body),
            }
        }
    }

    fn block(&self, block: &mut Block) {
        for stmt in &mut block.stmts {
            self.stmt(stmt);
        }
    }

    fn stmt(&self, stmt: &mut Stmt) {
        match &mut stmt.kind {
            StmtKind::Let { value, .. } | StmtKind::LetMany { value, .. } => self.expr(value),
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
            StmtKind::If(stmt) => {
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
            StmtKind::For(stmt) => self.for_stmt(stmt),
            StmtKind::Parallel { max, body } => {
                if let Some(max) = max {
                    self.expr(max);
                }
                match body {
                    ParallelBody::Block(block) => self.block(block),
                    ParallelBody::For(stmt) => self.for_stmt(stmt),
                }
            }
            StmtKind::With { scope, body } => {
                self.expr(scope);
                self.block(body);
            }
            StmtKind::Return(values) => {
                for value in values {
                    self.expr(value);
                }
            }
            StmtKind::Expr(value) => self.expr(value),
            StmtKind::Block(block) => self.block(block),
            StmtKind::Break | StmtKind::Fail(_) | StmtKind::Shell(_) => {}
        }
    }

    fn for_stmt(&self, stmt: &mut ForStmt) {
        self.for_iter(&mut stmt.head.iter);
        self.block(&mut stmt.body);
    }

    fn for_iter(&self, iter: &mut ForIter) {
        match iter {
            ForIter::Expr(value) => self.expr(value),
            ForIter::Range { lo, hi } => {
                self.expr(lo);
                self.expr(hi);
            }
        }
    }

    fn expr(&self, expr: &mut Expr) {
        match &mut expr.kind {
            ExprKind::List(items) => items.iter_mut().for_each(|item| self.expr(item)),
            ExprKind::Map(entries) => {
                for entry in entries {
                    unquote(&mut entry.key);
                    self.expr(&mut entry.value);
                }
            }
            ExprKind::StructLit { fields, .. } => {
                fields
                    .iter_mut()
                    .for_each(|field| self.expr(&mut field.value));
            }
            ExprKind::Paren(inner) => self.expr(inner),
            ExprKind::Unary { operand, .. } => self.expr(operand),
            ExprKind::Binary { lhs, rhs, .. }
            | ExprKind::Send {
                agent: lhs,
                prompt: rhs,
            } => {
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
                args.iter_mut().for_each(|arg| self.expr(&mut arg.value));
            }
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Duration { .. }
            | ExprKind::Str(_)
            | ExprKind::Bool(_)
            | ExprKind::SelfRef
            | ExprKind::Name(_)
            | ExprKind::EnumValue(_)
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
            ExprKind::Bool(_) => TypeKind::Bool,
            ExprKind::Paren(inner) => self.infer(inner, seen)?,
            ExprKind::Unary {
                op: UnaryOp::Not, ..
            } => TypeKind::Bool,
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
            ExprKind::Map(entries) => TypeKind::Map(Box::new(synthesized(
                self.one_type(entries.iter().map(|e| &e.value), seen)?,
            ))),
            ExprKind::Binary { op, lhs, rhs, .. } => match op {
                BinaryOp::Or | BinaryOp::And => TypeKind::Bool,
                op if op.is_comparison() => TypeKind::Bool,
                BinaryOp::Coalesce => match (self.infer(lhs, seen), self.infer(rhs, seen)) {
                    (Some(l), Some(r)) if l != r => return None,
                    (Some(ty), _) | (None, Some(ty)) => ty,
                    (None, None) => return None,
                },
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

    /// The one type every expression infers to; none for no expressions, or two types.
    fn one_type<'e>(
        &self,
        mut exprs: impl Iterator<Item = &'e Expr>,
        seen: &mut Vec<String>,
    ) -> Option<TypeKind> {
        let first = self.infer(exprs.next()?, seen)?;
        for expr in exprs {
            if self.infer(expr, seen)? != first {
                return None;
            }
        }
        Some(first)
    }
}

/// A type the source did not write, so it has no span.
fn synthesized(kind: TypeKind) -> Type {
    Type {
        kind,
        span: Span::default(),
    }
}

/// Unquotes a quoted key that a bare identifier spells the same.
fn unquote(key: &mut MapKey) {
    if key.quoted && is_identifier(&key.name) && Keyword::from_word(&key.name).is_none() {
        key.quoted = false;
    }
}
