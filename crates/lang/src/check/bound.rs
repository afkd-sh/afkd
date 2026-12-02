//! `fn.partial(p, name=value, …)` (reference §6.6): a proc value of proc `p` with the parameters
//! the call names set, each to a copy of its value. `p` is named directly, since the call
//! sets parameters by the names `p`'s declaration writes and a proc type keeps no positional
//! one's (§2.7).
//! The call uses `p` as a value of the type it gives, so a call through a value of that
//! type reaches `p` (§6.4).

use std::sync::Arc;

use super::{key, no_parameter, signed, strip_parens, Checker, Scope, Why, VALUE};
use crate::ast::{self, Arg, DeclValue, Expr, ExprKind};
use crate::diag::Diagnostic;
use crate::resolve::{and_list, flatten, member_key, Target};
use crate::stdlib;
use crate::suggest::nearest;
use crate::types::{with_article as a, ParamTy, ProcSig, SigParam, Type};

/// What an `fn.partial` sets (§8.6), as [`Checker::partial_of`] finds it.
#[derive(Clone)]
pub(super) struct PartialOf<'a> {
    /// The proc it names.
    pub(super) decl: &'a ast::Decl,
    /// The proc's parameters it leaves unset, in order.
    pub(super) unset: Vec<SigParam>,
    /// The proc's return types.
    pub(super) rets: Vec<Type>,
}

/// The hint of an `fn.partial` whose first argument names no proc.
const NAME_A_PROC: &str = "name a proc declared with ::, as in fn.partial(comment, card=card)";

impl<'a> Checker<'a> {
    /// Whether `callee` is `std:fn`'s `partial`, through whatever name the file binds the
    /// package as.
    pub(super) fn is_partial(&self, sc: &Scope<'a>, callee: &Expr) -> bool {
        self.std_callee(sc, callee)
            .is_some_and(|f| f.binds_a_proc())
    }

    /// The type of `fn.partial(args)`, the call `expr` (§8.6): a proc value of the proc its first
    /// argument names, of that proc's parameters `args` leaves unset, in order, each as the
    /// proc's type writes it (§2.7), and its return types, as [`partial_of`](Self::partial_of)
    /// finds them. What it sets is kept by the call's place, for a name that holds it in an
    /// agent's `tools` (§9.8).
    pub(super) fn partial_call(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        args: &'a [Arg],
    ) -> Type {
        let Some(of) = self.partial_of(sc, expr, args) else {
            return Type::Unknown;
        };
        let bound = Arc::new(ProcSig {
            params: of.unset.iter().map(SigParam::proc_param).collect(),
            rets: of.rets.clone(),
        });
        let named = args.first().map_or(expr.span, |first| first.value.span);
        if !self.used_as_value(sc.file, named, of.decl, &bound) {
            return Type::Unknown;
        }
        self.partials.insert((sc.file, expr.span), of);
        Type::Proc(bound)
    }

    /// What `fn.partial(args)`, the call `expr`, sets (§8.6): the proc its first argument names,
    /// and that proc's parameters `args` leaves unset, in order. Its first argument names a
    /// proc, and every other argument sets one of the proc's parameters by name, once, to a
    /// value of its type. `None` for a call that names no proc, which is reported, or a proc
    /// read in its own defaults.
    pub(super) fn partial_of(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        args: &'a [Arg],
    ) -> Option<PartialOf<'a>> {
        let Some((first, rest)) = args.split_first() else {
            let diag =
                Diagnostic::error(expr.span, "missing argument p of fn.partial").hint(NAME_A_PROC);
            let diag = match stdlib::lookup(Some("fn"), "partial") {
                Some(partial) => signed(diag, &partial.signature()),
                None => diag,
            };
            self.push(sc.file, diag);
            return None;
        };
        self.stray_muts(sc, args);
        let decl = match &first.name {
            Some(name) => {
                self.push(
                    sc.file,
                    Diagnostic::error(name.span, "p is positional").hint("pass it in its place"),
                );
                None
            }
            None => self.named_proc(sc, &first.value),
        };
        let Some(decl) = decl else {
            self.not_a_named_proc(sc, first);
            for arg in rest {
                self.expr(sc, &arg.value, None, VALUE);
            }
            return None;
        };
        // A proc that takes type parameters has no one type to set them in (§8.7).
        if !decl.type_params().is_empty() {
            let shown = self.text(sc.file, first.value.span);
            self.takes_types(
                sc,
                decl,
                first.value.span,
                "fn.partial takes a proc without type parameters",
                format!("call {shown} from a proc of your own and pass that"),
            );
            for arg in rest {
                self.expr(sc, &arg.value, None, VALUE);
            }
            return None;
        }
        // A proc read in its own defaults is `Unknown`, as a proc value is there.
        if self.sig_building.contains(&key(decl)) {
            for arg in rest {
                self.expr(sc, &arg.value, None, VALUE);
            }
            return None;
        }
        let sig = self.proc_sig(decl);
        let shown = self.text(sc.file, strip_parens(&first.value).span);
        let spellings: Vec<&str> = sig.params.iter().map(|p| p.name.as_str()).collect();
        let positional: Vec<&str> = sig
            .params
            .iter()
            .filter(|p| !p.named_only)
            .map(|p| p.name.as_str())
            .collect();
        let mut set: Vec<Option<&'a Arg>> = vec![None; sig.params.len()];
        for (index, arg) in rest.iter().enumerate() {
            let Some(name) = &arg.name else {
                let value = self.text(sc.file, arg.value.span);
                // The parameter in the argument's place, which it was likely written for.
                let hint = match positional.get(index) {
                    Some(&param) => format!("write {param}={value}"),
                    None if spellings.is_empty() => format!("{shown} takes no parameters"),
                    None => format!("its parameters are {}", and_list(&spellings)),
                };
                self.push(
                    sc.file,
                    Diagnostic::error(arg.span, "fn.partial sets each parameter by name")
                        .hint(hint),
                );
                self.expr(sc, &arg.value, None, VALUE);
                continue;
            };
            let Some(i) = spellings.iter().position(|s| *s == name.name) else {
                let near = nearest(&name.name, &spellings);
                let diag = signed(no_parameter(&sig, shown, name, near, &spellings), &sig);
                self.push(sc.file, diag);
                self.expr(sc, &arg.value, None, VALUE);
                continue;
            };
            if let Some(earlier) = set[i] {
                let note = format!("the first is here {}", self.at(sc.file, earlier.span));
                self.push(
                    sc.file,
                    Diagnostic::error(name.span, format!("fn.partial sets {} twice", name.name))
                        .note(note)
                        .hint("drop one of them"),
                );
                self.expr(sc, &arg.value, None, VALUE);
                continue;
            }
            set[i] = Some(arg);
            let param = &sig.params[i];
            // A call through the value passes the variable, which the value cannot hold.
            if param.mutable {
                self.push(
                    sc.file,
                    Diagnostic::error(
                        name.span,
                        format!("fn.partial cannot set mut {}", param.name),
                    )
                    .hint(
                        "a mut parameter is the caller's variable: pass it mut where the value \
                         is called",
                    ),
                );
            }
            match &param.ty {
                ParamTy::Is(ty) => {
                    let why = Why::Param {
                        param,
                        callee: shown,
                    };
                    self.expect(sc, &arg.value, ty, VALUE, why);
                }
                // A proc's parameter is of one type.
                _ => {
                    self.expr(sc, &arg.value, None, VALUE);
                }
            }
        }
        let unset = sig
            .params
            .iter()
            .zip(&set)
            .filter(|(_, arg)| arg.is_none())
            .map(|(param, _)| param.clone())
            .collect();
        Some(PartialOf {
            decl,
            unset,
            rets: sig.rets.clone(),
        })
    }

    /// The proc `expr` names directly, as [`named_decl`](Self::named_decl) finds it. `None` for
    /// anything else, a value of a proc type among them.
    pub(super) fn named_proc(&self, sc: &Scope<'a>, expr: &Expr) -> Option<&'a ast::Decl> {
        self.named_decl(sc, expr)
            .filter(|decl| matches!(decl.value, DeclValue::Proc(_)))
    }

    /// The declaration `expr` names directly: one in scope by its name, a local one included,
    /// or a package's, `deploy.ship`. `None` for a local, `_` or anything else.
    pub(super) fn named_decl(&self, sc: &Scope<'a>, expr: &Expr) -> Option<&'a ast::Decl> {
        let (root, members) = flatten(strip_parens(expr));
        let ExprKind::Name(name) = &root.kind else {
            return None;
        };
        if name == "_" || sc.local(name).is_some() {
            return None;
        }
        match (self.lookup(sc.file, name, root.span)?, members.as_slice()) {
            (Target::Decl { decl, .. }, []) => Some(decl),
            (Target::Package(pkg), [(member, _)]) => self.resolved.packages[pkg]
                .names
                .get(&member_key(member))
                .map(|declared| declared.decl),
            _ => None,
        }
    }

    /// Reports `first`, `fn.partial`'s first argument, which names no proc: its type, typed here,
    /// says what it is, and a value of a proc type is told why it does not do.
    fn not_a_named_proc(&mut self, sc: &mut Scope<'a>, first: &'a Arg) {
        let ty = self.expr(sc, &first.value, None, VALUE);
        // A named one was reported, and a value of an unknown type was too.
        if first.name.is_some() || matches!(ty, Type::Unknown | Type::Never) {
            return;
        }
        let shown = self.text(sc.file, first.value.span);
        let (what, hint) = match &ty {
            Type::Proc(_) => (
                format!("a {ty} value"),
                format!("{NAME_A_PROC}: a proc value's type keeps no positional parameter names"),
            ),
            _ => (a(&ty), NAME_A_PROC.to_owned()),
        };
        self.push(
            sc.file,
            Diagnostic::error(
                first.value.span,
                format!("fn.partial's first argument is a proc, and {shown} is {what}"),
            )
            .hint(hint),
        );
    }
}
