//! The `rebuilt-arm` rule (reference §4.14, §16.4). An arm that takes a member apart only to
//! build the same value again is warned, since a last arm that binds the whole value gives it
//! back:
//!
//! ```afk
//! match release_tag(body) {
//!   Err(e) => Err(e)                     // write e => e as the last arm
//!   Ok(tag) => Ok("#{BASE}/#{tag}")
//! }
//! ```
//!
//! The rule fires on an arm when all of these hold:
//!
//! - it has no guard, and its pattern is `Member(a, …)` with a plain name in every place, at
//!   least one: no `mut`, `_` or literal. A bare `Low` and `Ok()` have nothing to rebuild;
//! - its body is one expression, alone or the only statement of a `{ … }` block, parentheses
//!   aside, a call that builds the same member from the same names in the same order: `Ok` or
//!   `Err` on a result, the member of the matched enum on an enum, its arguments positional,
//!   with no `mut` and no pipe;
//! - the `match` gives a value of the type the matched value has, so `Err(e) => Err(e)` over
//!   a `result[str, E]` in a proc that returns a `result[nil, E]` is not flagged, as the last
//!   arm `e => e` would give the `result[str, E]`;
//! - no arm of the `match` is a catch-all, guarded or not: `_`, a name, or a bare word that
//!   binds the whole value.
//!
//! Of several arms that qualify only the last is warned, since only one can become the last
//! arm. Moving it there changes nothing the `match` does: another arm of its member would
//! already be a second arm for the case, and the guarded or literal arms of that member above
//! it still run first.
//!
//! The name the hint writes is the pattern's own when the member carries one value, which the
//! arm took already. Otherwise it is the first of `e`, `e2`, `e3`, … that nothing names where
//! the `match` stands: no local, parameter, loop variable or outer arm name, and no local
//! definition of the file, which is wider than the resolver refuses, so the name it picks
//! always loads.

use super::members::Built;
use super::value::Gives;
use super::{strip_parens, Cases, Checker, Scope};
use crate::ast::{
    Arg, Expr, ExprKind, MatchArm, MatchStmt, PatternKind, PatternPlace, PlaceKind, Stmt, StmtKind,
};
use crate::diag::{Diagnostic, Lint};
use crate::resolve::member_key;
use crate::types::Type;

impl<'a> Checker<'a> {
    /// §16.4: an arm of `stmt` that gives back the value it took. `ty` is the type of the
    /// value matched, `cases` its cases and `gives` what the `match` gave. Called once every
    /// arm's frame is popped, so the name it picks is judged where the `match` stands.
    pub(super) fn rebuilt_arm(
        &mut self,
        sc: &Scope<'a>,
        stmt: &'a MatchStmt,
        ty: &Type,
        cases: &Cases,
        gives: &Gives<'a>,
    ) {
        let Gives::Value(value, _) = gives else {
            return;
        };
        if value != ty || matches!(ty, Type::Unknown | Type::Never) || matches!(cases, Cases::Open)
        {
            return;
        }
        if stmt.arms.iter().any(|arm| self.takes_the_rest(sc, arm)) {
            return;
        }
        let Some(arm) = stmt
            .arms
            .iter()
            .rev()
            .find(|arm| self.gives_back(sc, arm, ty, cases))
        else {
            return;
        };
        let name = self.rebuilt_name(sc, arm);
        let diag = Diagnostic::warning(
            Lint::RebuiltArm,
            arm.span,
            format!("this arm gives back the value it took; write {name} => {name}"),
        )
        .hint(format!("write {name} => {name} as the last arm"));
        self.push(sc.file, diag);
    }

    /// Whether `arm` is a catch-all, guarded or not: `_`, a name, a bare word that binds the
    /// whole value, or one the parser could not read.
    fn takes_the_rest(&self, sc: &Scope<'a>, arm: &MatchArm) -> bool {
        match &arm.pattern.kind {
            PatternKind::Any | PatternKind::Bind(_) | PatternKind::Error => true,
            PatternKind::Member { places: None, .. } => self
                .resolved
                .bound_words
                .contains(&(sc.file, arm.pattern.span)),
            PatternKind::Member { .. } => false,
        }
    }

    /// Whether `arm` takes a member's values by name and builds that member from them again.
    fn gives_back(&self, sc: &Scope<'a>, arm: &'a MatchArm, ty: &Type, cases: &Cases) -> bool {
        if arm.guard.is_some() {
            return false;
        }
        let PatternKind::Member {
            name,
            places: Some(places),
        } = &arm.pattern.kind
        else {
            return false;
        };
        if places.is_empty() {
            return false;
        }
        let Some(names) = place_names(places) else {
            return false;
        };
        let Some((callee, args)) = rebuilt_call(&arm.body) else {
            return false;
        };
        same_names(args, &names) && self.same_member(sc, callee, &name.name, ty, cases)
    }

    /// Whether `callee`, a call's, builds member `member` of the type matched: `Ok` or `Err`
    /// by that name on a result, the enum's member `member` on an enum.
    fn same_member(
        &self,
        sc: &Scope<'a>,
        callee: &'a Expr,
        member: &str,
        ty: &Type,
        cases: &Cases,
    ) -> bool {
        match cases {
            Cases::Result(..) => matches!(&callee.kind, ExprKind::Name(name) if name == member),
            Cases::Enum(_) => match self.member_callee(sc, callee, Some(ty)) {
                Some(Built::Bare {
                    ty: built, name, ..
                }) => built == *ty && name == member,
                Some(Built::Full {
                    ty: built,
                    member: written,
                    ..
                }) => built == *ty && member_key(written) == member,
                None => false,
            },
            Cases::Open => false,
        }
    }

    /// The name the last arm is written with: the pattern's own for one value, else the
    /// first of `e`, `e2`, `e3`, … that nothing names where the `match` stands.
    fn rebuilt_name(&self, sc: &Scope<'a>, arm: &MatchArm) -> String {
        let places = match &arm.pattern.kind {
            PatternKind::Member {
                places: Some(places),
                ..
            } => place_names(places).unwrap_or_default(),
            _ => Vec::new(),
        };
        if let [only] = places.as_slice() {
            return (*only).to_owned();
        }
        let mut number = 1;
        loop {
            let name = match number {
                1 => "e".to_owned(),
                n => format!("e{n}"),
            };
            if !self.name_is_taken(sc, &name) {
                return name;
            }
            number += 1;
        }
    }

    /// Whether `name` is a local, a parameter, a loop variable or an outer arm's name where
    /// the `match` stands, or the name of a local definition in the file. The checker holds no
    /// scope chain for local definitions, so this takes every one of the file's.
    fn name_is_taken(&self, sc: &Scope<'a>, name: &str) -> bool {
        sc.local(name).is_some()
            || self
                .resolved
                .locals
                .defs
                .values()
                .any(|def| def.file == sc.file && def.decl.name.name == name)
    }
}

/// The names of `places`, in order, when each is a plain name: no `mut`, `_` or literal.
fn place_names(places: &[PatternPlace]) -> Option<Vec<&str>> {
    places
        .iter()
        .map(|place| match (&place.kind, place.mutable) {
            (PlaceKind::Bind(name), None) => Some(name.name.as_str()),
            _ => None,
        })
        .collect()
}

/// The call an arm's body is: its one expression, alone or the only statement of a block,
/// parentheses aside.
fn rebuilt_call(body: &Stmt) -> Option<(&Expr, &[Arg])> {
    let only = match &body.kind {
        StmtKind::Block(block) => match block.stmts.as_slice() {
            [only] => only,
            _ => return None,
        },
        _ => body,
    };
    let StmtKind::Expr(expr) = &only.kind else {
        return None;
    };
    match &strip_parens(expr).kind {
        ExprKind::Call { callee, args } => Some((callee, args)),
        _ => None,
    }
}

/// Whether `args` are `names`, each positional, with no `mut` and no pipe, in order.
fn same_names(args: &[Arg], names: &[&str]) -> bool {
    args.len() == names.len()
        && args.iter().zip(names).all(|(arg, name)| {
            arg.name.is_none()
                && arg.mutable.is_none()
                && arg.pipe.is_none()
                && matches!(&arg.value.kind, ExprKind::Name(written) if written == name)
        })
}
