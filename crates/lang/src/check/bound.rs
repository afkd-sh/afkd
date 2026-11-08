//! `bind(p, ~name=value, …)` (lang-v2 §8.6): a proc value of proc `p` with the parameters
//! the call names set, each to a copy of its value. `p` is named directly, since the call
//! sets parameters by the names `p`'s declaration writes and a proc type keeps none (§2.7).
//! The call uses `p` as a value of the type it gives, so a call through a value of that
//! type reaches `p` (§8.2).

use std::sync::Arc;

use super::{key, no_parameter, strip_parens, Checker, Scope, Why, VALUE};
use crate::ast::{self, Arg, DeclValue, Expr, ExprKind};
use crate::diag::Diagnostic;
use crate::resolve::{and_list, flatten, member_key, Target};
use crate::suggest::nearest;
use crate::types::{with_article as a, ParamTy, ProcSig, SigParam, Type};

/// What a `bind` sets (§8.6), as [`Checker::bind_of`] finds it.
pub(super) struct BindOf<'a> {
    /// The proc it names.
    pub(super) decl: &'a ast::Decl,
    /// The proc's parameters it leaves unset, in order.
    pub(super) unset: Vec<SigParam>,
    /// The proc's return types.
    pub(super) rets: Vec<Type>,
}

/// The hint of a `bind` whose first argument names no proc.
const NAME_A_PROC: &str = "name a proc declared with ::, as in bind(comment, ~card)";

impl<'a> Checker<'a> {
    /// Whether `callee` is the prelude's `bind`.
    pub(super) fn is_bind(&self, sc: &Scope<'a>, callee: &Expr) -> bool {
        let ExprKind::Name(name) = &callee.kind else {
            return false;
        };
        name != "_"
            && sc.local(name).is_none()
            && matches!(
                self.lookup(sc.file, name, callee.span),
                Some(Target::Prelude("bind"))
            )
    }

    /// The type of `bind(args)`, the call `expr` (§8.6): a proc value of the proc its first
    /// argument names, of that proc's parameters `args` leaves unset, in order, and its
    /// return types, as [`bind_of`](Self::bind_of) finds them. A named-only parameter left
    /// unset makes it no proc value (§8.1).
    pub(super) fn bind_call(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        args: &'a [Arg],
    ) -> Type {
        let Some(of) = self.bind_of(sc, expr, args) else {
            return Type::Unknown;
        };
        if let Some(param) = of.unset.iter().find(|p| p.named_only) {
            let name = &param.name;
            let call = self.text(sc.file, expr.span);
            let shown = args.first().map_or("", |first| {
                self.text(sc.file, strip_parens(&first.value).span)
            });
            self.push(
                sc.file,
                Diagnostic::error(
                    expr.span,
                    format!("{call} is not a value: its parameter ~{name} is named-only"),
                )
                .hint(format!("set it too: bind({shown}, …, ~{name}=…)")),
            );
            return Type::Unknown;
        }
        let bound = Arc::new(ProcSig {
            params: of
                .unset
                .iter()
                .map(|p| (p.name.clone(), p.ty.ty()))
                .collect(),
            rets: of.rets,
        });
        self.used_as_value(of.decl, &bound);
        Type::Proc(bound)
    }

    /// What `bind(args)`, the call `expr`, sets (§8.6): the proc its first argument names,
    /// and that proc's parameters `args` leaves unset, in order. Its first argument names a
    /// proc, and every other argument sets one of the proc's parameters by name, once, to a
    /// value of its type. `None` for a call that names no proc, which is reported, or a proc
    /// read in its own defaults.
    pub(super) fn bind_of(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        args: &'a [Arg],
    ) -> Option<BindOf<'a>> {
        let Some((first, rest)) = args.split_first() else {
            self.push(
                sc.file,
                Diagnostic::error(expr.span, "missing argument p of bind").hint(NAME_A_PROC),
            );
            return None;
        };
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
                    Some(&param) if value == param => format!("write ~{param}"),
                    Some(&param) => format!("write ~{param}={value}"),
                    None if spellings.is_empty() => format!("{shown} takes no parameters"),
                    None => format!("its parameters are {}", and_list(&spellings)),
                };
                self.push(
                    sc.file,
                    Diagnostic::error(arg.span, "bind sets each parameter by name, with ~")
                        .hint(hint),
                );
                self.expr(sc, &arg.value, None, VALUE);
                continue;
            };
            let Some(i) = spellings.iter().position(|s| *s == name.name) else {
                let near = nearest(&name.name, &spellings);
                let diag = no_parameter(&sig, shown, name, near, &spellings);
                self.push(sc.file, diag);
                self.expr(sc, &arg.value, None, VALUE);
                continue;
            };
            if let Some(earlier) = set[i] {
                let note = format!("the first is here {}", self.at(sc.file, earlier.span));
                self.push(
                    sc.file,
                    Diagnostic::error(name.span, format!("bind sets {} twice", name.name))
                        .note(note)
                        .hint(format!("drop one ~{}", name.name)),
                );
                self.expr(sc, &arg.value, None, VALUE);
                continue;
            }
            set[i] = Some(arg);
            let param = &sig.params[i];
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
        Some(BindOf {
            decl,
            unset,
            rets: sig.rets.clone(),
        })
    }

    /// The proc `expr` names directly: one in scope by its name, a local one included, or a
    /// package's, `deploy.ship`. `None` for anything else, a value of a proc type among
    /// them.
    pub(super) fn named_proc(&self, sc: &Scope<'a>, expr: &Expr) -> Option<&'a ast::Decl> {
        let (root, members) = flatten(strip_parens(expr));
        let ExprKind::Name(name) = &root.kind else {
            return None;
        };
        if name == "_" || sc.local(name).is_some() {
            return None;
        }
        let decl = match (self.lookup(sc.file, name, root.span)?, members.as_slice()) {
            (Target::Decl { decl, .. }, []) => decl,
            (Target::Package(pkg), [(member, _)]) => {
                self.resolved.packages[pkg]
                    .names
                    .get(&member_key(member))?
                    .decl
            }
            _ => return None,
        };
        matches!(decl.value, DeclValue::Proc(_)).then_some(decl)
    }

    /// Reports `first`, `bind`'s first argument, which names no proc: its type, typed here,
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
                format!("{NAME_A_PROC}: a proc value's type keeps no parameter names"),
            ),
            _ => (a(&ty), NAME_A_PROC.to_owned()),
        };
        self.push(
            sc.file,
            Diagnostic::error(
                first.value.span,
                format!("bind's first argument is a proc, and {shown} is {what}"),
            )
            .hint(hint),
        );
    }
}
