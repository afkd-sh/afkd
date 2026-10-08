//! What `afkd fmt` settles in the tree itself before it prints: the order of the
//! imports, packages then plugins, each sorted by path, and the spellings lang-v2
//! leaves to it (§8.1, §2.6, §7.11):
//! - a parameter default prints as `name := value`, so `name: T = value` loses its type,
//!   when the value's own syntax, or a constant declared at the top level of the same
//!   file, gives exactly `T`. An annotation that says more than the value stays: an
//!   enum's `.member` or `Name.member` default, an empty list or map, an int under
//!   `float`, or a type only the checker knows (a constant of another file, `env.get(…)`),
//!   which one file does not have. A `fail(…)` among list items or operands takes the
//!   others' type, as the checker gives it (§7.10), and alone infers nothing. A
//!   `name := value` is never given a type;
//! - a quoted map key that is a plain identifier prints unquoted. A keyword is not one:
//!   it lexes as the keyword, which no map key may be;
//! - an `sh("…")` call becomes the `$` line or `$` value that runs the same command
//!   (§7.11) when it is a statement, or the whole right side of a `:=`, `=` or a
//!   one-value `return`, and its one argument is a plain `"…"` string a `$` line can
//!   spell. Options, a constant, a backtick string, an interpolation (which `sh`
//!   inserts unquoted and a `$` line quotes), a comment inside the call, or any text a
//!   `$` line reads differently keep the call. A comment trailing the statement moves to
//!   the line above, since nothing may follow a `$` command on its line.
//!
//! - a setting's list of one item is that item (§4.3), as a list key reads a lone value
//!   as a list of one: `match [ "**/*.md" ]` prints `match "**/*.md"`. A list or map item
//!   keeps its brackets, since `key [ a ]` and `key { }` would read as something else,
//!   and so does a list holding a comment, which has nowhere else to go.
//!
//! The interpolations of strings print as written, so nothing inside one is rewritten.

use std::collections::HashMap;

use super::shape;
use crate::ast::{
    AssignOp, BinaryOp, Block, Body, Decl, DeclValue, Else, Expr, ExprKind, File, ForIter, ForStmt,
    Ident, ImportKind, Item, MapKey, ParallelBody, Param, QName, SettingValue, Stmt, StmtKind,
    StrKind, StrLit, StrPart, Trivia, Type, TypeKind, UnaryOp,
};
use crate::diag::Span;
use crate::lexer::{is_identifier, Keyword};

/// Sorts the imports, std packages first, then packages and plugins, each by path, and
/// settles every spelling in a package file.
pub(super) fn apply(file: &mut File) {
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
            _ => None,
        })
        .collect();
    let canon = Canon { consts };
    for item in &mut file.items {
        canon.item(item);
    }
}

/// Settles the map keys and `sh` calls of a settings file, which has no parameters.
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
            Item::Decl(decl) => self.decl(decl),
            Item::Daemon(daemon) => self.body(&mut daemon.body),
        }
    }

    /// A declaration, top-level or local (§4.4). A local constant is not in
    /// [`Self::consts`], so a default naming one keeps its annotation.
    fn decl(&self, decl: &mut Decl) {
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
            DeclValue::Schema(decl) => {
                for default in decl.fields.iter_mut().filter_map(|f| f.default.as_mut()) {
                    self.expr(default);
                }
            }
            DeclValue::Instance(decl) => self.body(&mut decl.body),
            DeclValue::Struct(_) | DeclValue::Enum(_) => {}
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
                SettingValue::Expr(value) => {
                    unwrap_one(value);
                    self.expr(value);
                }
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
            StmtKind::Decl(decl) => self.decl(decl),
            StmtKind::Break | StmtKind::Shell(_) => {}
        }
        dollar(stmt);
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
            | ExprKind::Shell(_)
            | ExprKind::Bool(_)
            | ExprKind::Nil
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

/// A type the source did not write, so it has no span.
fn synthesized(kind: TypeKind) -> Type {
    Type {
        kind,
        span: Span::default(),
    }
}

/// Rewrites an `sh("…")` call `stmt` runs, as a statement or as the whole right side of
/// a `:=`, `=` or `return`, into the `$` command that runs the same.
fn dollar(stmt: &mut Stmt) {
    let value = match &mut stmt.kind {
        StmtKind::Expr(call) => {
            let Some(line) = command(call) else {
                return;
            };
            stmt.kind = StmtKind::Shell(line);
            stmt.trivia.lead_trailing();
            return;
        }
        StmtKind::Let { value, .. }
        | StmtKind::Assign {
            op: AssignOp::Set,
            value,
            ..
        } => value,
        StmtKind::Return(values) if values.len() == 1 => &mut values[0],
        _ => return,
    };
    let Some(line) = command(value) else {
        return;
    };
    *value = Expr::new(ExprKind::Shell(line), value.span);
    stmt.trivia.lead_trailing();
}

/// The `$` command an `sh("…")` call runs as written: one positional plain `"…"`
/// argument, no comment anywhere in the call, and text a `$` line spells the same.
fn command(expr: &Expr) -> Option<StrLit> {
    let ExprKind::Call { callee, args } = &expr.kind else {
        return None;
    };
    let [arg] = args.as_slice() else {
        return None;
    };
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
    !text.is_empty()
        // The lexer drops the blanks after `$`, and trailing ones would be invisible.
        && !text.starts_with(' ')
        && !text.ends_with(' ')
        // A trailing `\` continues a `$` line onto the next.
        && !text.ends_with('\\')
        // A `$` line ends at its line, and a `\r` or any other control character is
        // not written in one.
        && !text.contains(char::is_control)
        // A `$` line interpolates `#{`; the call keeps a literal one as it is written.
        && !text.contains("#{")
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
