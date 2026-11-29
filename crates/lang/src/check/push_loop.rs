//! The `push-loop` rule (reference §4.6, §6.4, §14.24, §16.4). A `for` whose only job is to
//! build a list one `list.push` at a time, where one `list.map` or `list.filter` call gives
//! it, is warned at its head:
//!
//! ```afk
//! mut names: list[str] = [ ]
//! for l in labels {                      // build names with list.map
//!   list.push(mut names, l.name)
//! }
//! ```
//!
//! The rule is this narrow because the proc the hint writes is written inline, and a proc
//! written inline carries copies of the locals it reads and shares no variable with the code
//! around it (§6.4 "No closures over variables", §14.24 "A proc written inline is a proc value
//! too"). A loop whose body changes any other variable, passes a second place with `mut`,
//! reads the list it builds or does more than the one push cannot move into that proc, and a
//! list that is read or changed between its `[ ]` and the loop, or changed after it, is not
//! the loop's alone. So the rule fires only when all of these hold:
//!
//! - the list is a `mut` local declared `= [ ]` in a block, and the `for` is a statement of
//!   that same block, over a list, with one loop variable;
//! - the body is one statement: `list.push(mut <list>, <x>)`, which is the `list.map`, or an
//!   `if` with no pattern and no `else` whose block is `list.push(mut <list>, <item>)` of the
//!   loop variable itself, which is the `list.filter`;
//! - nothing reads the list before the loop, nor in the iterated value, the item or the
//!   condition, and nothing changes it after the loop;
//! - the body changes nothing but the list, by the one push.

use std::ops::ControlFlow;

use super::{assignment, assignments, mut_places, Checker, Declared, Local, Scope};
use crate::ast::{Else, Expr, ExprKind, ForIter, ForStmt, IfStmt, ParallelBody, Stmt, StmtKind};
use crate::diag::{Diagnostic, Lint};
use crate::suggest::snippet;
use crate::types::Type;

/// A body's one push: its statement, the list it fills, the item it pushes, and the
/// condition it is under.
struct Push<'s> {
    stmt: &'s Stmt,
    list: &'s str,
    item: &'s Expr,
    cond: Option<&'s Expr>,
}

impl<'a> Checker<'a> {
    /// §16.4: a `for` that builds a list with `list.push` where `list.map` or `list.filter`
    /// gives it. `iterated` is the type of the value the loop runs over, `None` for a range.
    /// Called before the loop's own frame is pushed, so the list's lookup finds the `:=`
    /// outside it.
    pub(super) fn push_loop(&mut self, sc: &Scope<'a>, stmt: &'a ForStmt, iterated: Option<&Type>) {
        let ForIter::Expr(iter) = &stmt.head.iter else {
            return;
        };
        let [bind] = stmt.head.binds.as_slice() else {
            return;
        };
        if bind.name == "_" || !matches!(iterated, Some(Type::List(_))) {
            return;
        }
        let Some(push) = self.body_push(sc, stmt, &bind.name) else {
            return;
        };
        let Some(Local {
            declared: Declared::Let { value, rest },
            branch,
            ..
        }) = sc.local(push.list)
        else {
            return;
        };
        if !matches!(&value.kind, ExprKind::List(items) if items.is_empty())
            || *branch != sc.branch
            || push.list == bind.name
        {
            return;
        }
        let Some(at) = rest
            .iter()
            .position(|s| matches!(&s.kind, StmtKind::For(f) if std::ptr::eq(f, stmt)))
        else {
            return;
        };
        let (before, after) = (&rest[..at], &rest[at + 1..]);
        let read = names_in_stmts(before, push.list)
            || names_in_expr(iter, push.list)
            || names_in_expr(push.item, push.list)
            || push.cond.is_some_and(|cond| names_in_expr(cond, push.list));
        if read || assignment(after, push.list).is_some() {
            return;
        }
        // The push is the one statement of the body that changes anything, and it passes the
        // list alone with `mut`.
        let mut changing = Vec::new();
        let _ = assignments(&stmt.body.stmts, None, &mut |s, _| {
            changing.push(s);
            ControlFlow::<()>::Continue(())
        });
        if !matches!(changing.as_slice(), [only] if std::ptr::eq(*only, push.stmt))
            || mut_places(push.stmt).len() != 1
        {
            return;
        }
        let call = if push.cond.is_some() { "filter" } else { "map" };
        let ns = self
            .resolved
            .files
            .get(&sc.file)
            .map_or("list", |scope| scope.std.namespace_name("list"));
        let iterated = snippet(self.text(sc.file, iter.span));
        let diag = Diagnostic::warning(
            Lint::PushLoop,
            stmt.head.span,
            format!("build {} with list.{call}", push.list),
        )
        .hint(format!(
            "{ns}.{call}({iterated}, proc({}) {{ … }})",
            bind.name
        ));
        self.push(sc.file, diag);
    }

    /// The one `list.push(mut <list>, <x>)` the body of `stmt` is, or the one under an `if`
    /// with no pattern and no `else` that pushes `bind` itself.
    fn body_push<'s>(&self, sc: &Scope<'a>, stmt: &'s ForStmt, bind: &str) -> Option<Push<'s>> {
        let [only] = stmt.body.stmts.as_slice() else {
            return None;
        };
        match &only.kind {
            StmtKind::Expr(call) => self.push_call(sc, only, call, None),
            StmtKind::If(IfStmt {
                cond,
                pattern: None,
                then,
                else_: None,
                ..
            }) => {
                let [inner] = then.stmts.as_slice() else {
                    return None;
                };
                let StmtKind::Expr(call) = &inner.kind else {
                    return None;
                };
                let push = self.push_call(sc, inner, call, Some(cond))?;
                matches!(&push.item.kind, ExprKind::Name(item) if item == bind).then_some(push)
            }
            _ => None,
        }
    }

    /// `call` as `list.push(mut <list>, <item>)`: the std function through whatever name the
    /// file binds `list` as, two positional arguments, none piped, the first a bare local
    /// passed with `mut`.
    fn push_call<'s>(
        &self,
        sc: &Scope<'a>,
        stmt: &'s Stmt,
        call: &'s Expr,
        cond: Option<&'s Expr>,
    ) -> Option<Push<'s>> {
        let ExprKind::Call { callee, args } = &call.kind else {
            return None;
        };
        let func = self.std_callee(sc, callee)?;
        if func.ns != Some("list") || func.name != "push" {
            return None;
        }
        let [list, item] = args.as_slice() else {
            return None;
        };
        if args
            .iter()
            .any(|arg| arg.name.is_some() || arg.pipe.is_some())
            || list.mutable.is_none()
            || item.mutable.is_some()
        {
            return None;
        }
        let ExprKind::Name(list) = &list.value.kind else {
            return None;
        };
        Some(Push {
            stmt,
            list,
            item: &item.value,
            cond,
        })
    }
}

/// Whether any of `stmts` names local `name`, in an expression, a `match` guard or a block,
/// those of an `if`, `match`, `with`, `jailed` or `parallel` value and of an inline proc's
/// body included. Any mention counts, a read, an assignment or a `mut` argument.
fn names_in_stmts(stmts: &[Stmt], name: &str) -> bool {
    stmts.iter().any(|stmt| names_in_stmt(stmt, name))
}

fn names_in_stmt(stmt: &Stmt, name: &str) -> bool {
    if stmt.exprs().into_iter().any(|e| names_in_expr(e, name)) {
        return true;
    }
    match &stmt.kind {
        StmtKind::If(stmt) => names_in_if(stmt, name),
        StmtKind::Match(stmt) => names_in_arms(stmt, name),
        StmtKind::For(stmt) => names_in_stmts(&stmt.body.stmts, name),
        StmtKind::Parallel { body, .. } => names_in_parallel(body, name),
        StmtKind::With { body, .. } | StmtKind::Jailed { body, .. } | StmtKind::Block(body) => {
            names_in_stmts(&body.stmts, name)
        }
        _ => false,
    }
}

/// The blocks of `stmt`, its conditions being [`Stmt::exprs`]'s.
fn names_in_if(stmt: &IfStmt, name: &str) -> bool {
    names_in_stmts(&stmt.then.stmts, name)
        || match &stmt.else_ {
            Some(Else::If(next)) => names_in_if(next, name),
            Some(Else::Block(block)) => names_in_stmts(&block.stmts, name),
            None => false,
        }
}

fn names_in_arms(stmt: &crate::ast::MatchStmt, name: &str) -> bool {
    stmt.arms.iter().any(|arm| {
        arm.guard.as_ref().is_some_and(|g| names_in_expr(g, name)) || names_in_stmt(&arm.body, name)
    })
}

fn names_in_parallel(body: &ParallelBody, name: &str) -> bool {
    match body {
        ParallelBody::Block(block) => names_in_stmts(&block.stmts, name),
        ParallelBody::For(stmt) => names_in_stmts(&stmt.body.stmts, name),
    }
}

fn names_in_expr(expr: &Expr, name: &str) -> bool {
    let inside = match &expr.kind {
        ExprKind::Name(n) => return n == name,
        ExprKind::If(stmt) => names_in_if(stmt, name),
        ExprKind::Match(stmt) => names_in_arms(stmt, name),
        ExprKind::With(with) => names_in_stmts(&with.body.stmts, name),
        ExprKind::Jailed(jailed) => names_in_stmts(&jailed.body.stmts, name),
        ExprKind::Parallel(parallel) => names_in_parallel(&parallel.body, name),
        ExprKind::Proc(proc) => {
            proc.params
                .iter()
                .filter_map(|param| param.default.as_ref())
                .any(|default| names_in_expr(default, name))
                || names_in_stmts(&proc.body.stmts, name)
        }
        _ => false,
    };
    inside || expr.subexprs().into_iter().any(|e| names_in_expr(e, name))
}
