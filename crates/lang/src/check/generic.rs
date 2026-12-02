//! Procs that take type parameters (reference §6.7), `first[T] :: proc(xs: list[T]) -> T?`.
//! Inside such a proc a `T` is a type it knows nothing of, so its body only passes, stores
//! and returns one, or puts it in a list or a map. A call reads each type from the call's
//! brackets, `first[int](nums)`, else from its arguments, and one that only its returns
//! name from the declared type of the local the call goes to through `??`, as
//! `json.decode`'s is read (§14.10), else from the type the call's value is expected to
//! have, as in `rows: list[str] = empty()`. A proc passed as a value takes its types from the proc
//! type it fits. Each list of types its uses give it builds it once, an instance
//! ([`instance`](super::instance)).

use std::rc::Rc;
use std::sync::Arc;

use super::{and_list, key, Bound, Checker, Pos, Scope, Site, Why};
use crate::ast::{self, Expr, ExprKind};
use crate::diag::{Diagnostic, Span};
use crate::package::FileId;
use crate::types::{article, unify, ParamTy, ProcSig, SigParam, Signature, Type};

/// The hint on a load error naming the brackets a call's types are written in.
fn bracket_hint(shown: &str, vars: &[&str], local: bool) -> String {
    let types = vec!["str"; vars.len()].join(", ");
    let it = if vars.len() == 1 { "it" } else { "them" };
    let written = format!("write {it} in brackets, {shown}[{types}](…)");
    if local {
        format!("{written}, or give the local the value goes to through ?? a type")
    } else {
        written
    }
}

/// `cannot tell which type T of first is`, or of several `cannot tell which types A and B of
/// convert are`, at `span`.
fn unread(span: Span, shown: &str, vars: &[&str]) -> Diagnostic {
    let message = match vars {
        [one] => format!("cannot tell which type {one} of {shown} is"),
        _ => format!("cannot tell which types {} of {shown} are", and_list(vars)),
    };
    Diagnostic::error(span, message)
}

/// What an error says of proc `decl`, which takes type parameters, where `what` takes none:
/// `a tool's proc takes no type parameters, and id has T`.
pub(super) fn takes_types_message(what: &str, decl: &ast::Decl) -> String {
    let names: Vec<&str> = decl.type_params().iter().map(|p| p.name.as_str()).collect();
    format!("{what}, and {} has {}", decl.name.name, and_list(&names))
}

/// The hint on an error that does with a value of a type parameter (§8.7) what not every
/// type allows: what a body may do with one. `None` for any other type.
pub(super) fn type_param_hint(ty: &Type) -> Option<String> {
    let Type::Var(var) = ty else {
        return None;
    };
    let name = &var.name;
    Some(format!(
        "{name} is a type parameter of {}, so {} is only passed, stored, returned or put in a \
         list or a map",
        var.proc,
        article(name)
    ))
}

/// The types of a call's type parameters read so far (§8.7), by their place in the proc
/// `owner`'s brackets; `None` for one not read yet.
pub(super) struct Reading {
    /// The proc's file and the start of its name.
    pub(super) owner: (FileId, usize),
    /// Each type parameter's type, by its place.
    pub(super) types: Vec<Option<Type>>,
}

/// `sig` with each of its type parameters replaced by its type in `types`, by its place:
/// the signature a call binds against once its types are read. A type `types` leaves
/// `None` stays the parameter.
fn instance_sig(sig: &Signature, types: &[Option<Type>]) -> Signature {
    let Some(owner) = sig.vars.first().map(|var| var.owner) else {
        return sig.clone();
    };
    Signature {
        params: sig
            .params
            .iter()
            .map(|param| SigParam {
                ty: match &param.ty {
                    ParamTy::Is(ty) => ParamTy::Is(ty.subst(owner, types)),
                    other => other.clone(),
                },
                ..param.clone()
            })
            .collect(),
        rets: sig.rets.iter().map(|ret| ret.subst(owner, types)).collect(),
        at: sig.at,
        other: sig.other.clone(),
        vars: Vec::new(),
        written: sig.written.clone(),
    }
}

impl<'a> Checker<'a> {
    /// The proc that takes type parameters `expr` names, by its name or through its
    /// package: `first`, `shared.first`.
    pub(super) fn generic_proc(&self, sc: &Scope<'a>, expr: &Expr) -> Option<&'a ast::Decl> {
        self.named_proc(sc, expr)
            .filter(|decl| !decl.type_params().is_empty())
    }

    /// `sig`, the signature of proc `decl`, with the types `index` holds, the brackets
    /// after its name `callee` (§8.7), in place of its type parameters: one type, or as
    /// many as it takes in order, with those types. Brackets after a proc that takes none
    /// are reported and change nothing; brackets that hold another count of types are
    /// reported, and every type parameter is `Unknown`.
    pub(super) fn bracketed_sig(
        &mut self,
        sc: &Scope<'a>,
        decl: &'a ast::Decl,
        sig: &Rc<Signature>,
        callee: &Expr,
        index: &Expr,
    ) -> (Rc<Signature>, Vec<Option<Type>>) {
        let shown = self.text(sc.file, callee.span);
        if sig.vars.is_empty() {
            self.push(
                sc.file,
                Diagnostic::error(index.span, format!("{shown} takes no type in brackets"))
                    .hint(format!("drop the brackets: {shown}(…)")),
            );
            return (Rc::clone(sig), Vec::new());
        }
        let spans: Vec<Span> = match &index.kind {
            ExprKind::Types(types) => types.iter().map(|ty| ty.span).collect(),
            _ => vec![index.span],
        };
        let wanted = sig.vars.len();
        let types: Vec<Option<Type>> = if spans.len() == wanted {
            spans
                .iter()
                .map(|&span| Some(self.type_argument(sc.file, span)))
                .collect()
        } else {
            let noun = if wanted == 1 { "type" } else { "types" };
            let names: Vec<&str> = decl.type_params().iter().map(|p| p.name.as_str()).collect();
            self.push(
                sc.file,
                Diagnostic::error(
                    index.span,
                    format!(
                        "{shown} takes {wanted} {noun} in its brackets, found {}",
                        spans.len()
                    ),
                )
                .hint(format!(
                    "write one type for each of {}, in order",
                    and_list(&names)
                )),
            );
            vec![Some(Type::Unknown); wanted]
        };
        (Rc::new(instance_sig(sig, &types)), types)
    }

    /// Checks `arg`, passed for a parameter of type `ty` of a call of a proc that takes type
    /// parameters, `reading` holding those read so far (§8.7). Once `reading` gives every
    /// one `ty` names, `arg` is checked against the type it makes; else it is typed with
    /// nothing expected of it, the types still unread are read off its type, and it is
    /// checked against the type they make. A misfit is reported as `expected <ty>, found …`,
    /// and each type of `ty` it would have read is `Unknown`, so nothing more is reported of
    /// it. So is each type of `ty` left unread by an argument whose type is `!` or holds an
    /// `Unknown`, as one already reported does; a `nil` reads nothing and settles nothing.
    pub(super) fn generic_arg(
        &mut self,
        sc: &mut Scope<'a>,
        arg: &'a Expr,
        ty: &Type,
        reading: &mut Reading,
        why: Why<'_>,
        pos: Pos,
    ) {
        let Reading { owner, types } = reading;
        let owner = *owner;
        let known = ty.subst(owner, types);
        if !known.has_vars_of(owner) {
            self.expect(sc, arg, &known, pos, why);
            return;
        }
        let got = self.expr(sc, arg, None, pos);
        let before: Vec<bool> = types.iter().map(Option::is_some).collect();
        unify(&known, &got, owner, types);
        let unknowns: Vec<Option<Type>> = types
            .iter()
            .map(|ty| Some(ty.clone().unwrap_or(Type::Unknown)))
            .collect();
        let misfit = !got.fits(&known.subst(owner, &unknowns));
        if misfit {
            self.mismatch(sc, arg, &known, &got, &why);
        }
        let failed = got == Type::Never || got.holds_unknown();
        for (index, (slot, read)) in types.iter_mut().zip(before).enumerate() {
            let settles = (misfit && !read) || (failed && slot.is_none());
            if settles && known.has_var_of(owner, index) {
                *slot = Some(Type::Unknown);
            }
        }
    }

    /// The return types of a call of `callee`, the whole of it at `whole`, bound against
    /// `sig`, a proc's that takes type parameters, as `bound`, with the types read from its
    /// arguments (§8.7), and those types, `None` for one read from nothing. A type still
    /// unread is read from the local the call goes to through `??`, as the first return
    /// type's value, a `result[T, E]`'s `T` or a `T?`'s `T`, stands there, then, where the
    /// call gives one value, from the type `expected` of that value, as the sole return
    /// type stands there (§6.7). One read from none of them is reported, and is `Unknown`
    /// in the returns. Each proc with type parameters
    /// of its own `bound` holds back is then checked against the type its parameter's makes,
    /// which it takes its types from; one whose parameter's type names a type still unread is
    /// left to that report.
    pub(super) fn generic_rets(
        &mut self,
        sc: &mut Scope<'a>,
        sig: &Signature,
        bound: &Bound<'a>,
        whole: Span,
        callee: &Expr,
        expected: Option<&Type>,
    ) -> (Vec<Type>, Vec<Option<Type>>) {
        let owner = sig.vars[0].owner;
        let mut types = bound.types.clone();
        if types.iter().any(Option::is_none) {
            let into = self.reads_into.get(&(sc.file, whole)).cloned();
            if let (Some(into), Some(ret)) = (into, sig.rets.first()) {
                let value = match ret {
                    Type::Result(value, _) => value,
                    ret => ret.non_nil(),
                };
                unify(value, &into, owner, &mut types);
            }
        }
        // A type still unread is read from the type the one value is expected to have.
        if let ([ret], Some(expected)) = (sig.rets.as_slice(), expected) {
            if types.iter().any(Option::is_none) {
                unify(ret, expected.non_nil(), owner, &mut types);
            }
        }
        let shown = self.text(sc.file, callee.span);
        for &(index, arg, pos) in &bound.held {
            let param = &sig.params[index];
            let ParamTy::Is(ty) = &param.ty else {
                continue;
            };
            let known = ty.subst(owner, &types);
            if !known.has_vars_of(owner) {
                let why = Why::Param {
                    param,
                    callee: shown,
                };
                self.expect(sc, arg, &known, pos, why);
            }
        }
        let missing: Vec<&str> = sig
            .vars
            .iter()
            .zip(&types)
            .filter(|(_, ty)| ty.is_none())
            .map(|(var, _)| var.name.as_str())
            .collect();
        let filled: Vec<Option<Type>> = types
            .iter()
            .map(|ty| Some(ty.clone().unwrap_or(Type::Unknown)))
            .collect();
        if !missing.is_empty() {
            // Only a type its returns name is read from a local.
            let local = sig
                .rets
                .iter()
                .any(|ret| ret.subst(owner, &types) != ret.subst(owner, &filled));
            let diag =
                unread(callee.span, shown, &missing).hint(bracket_hint(shown, &missing, local));
            self.push(sc.file, diag);
        }
        let rets = sig
            .rets
            .iter()
            .map(|ret| ret.subst(owner, &filled))
            .collect();
        (rets, types)
    }

    /// Proc `decl`, which takes type parameters, named as a value at `expr` where
    /// `expected` is wanted (§8.7): of the type the proc type it fits gives it, its types
    /// read off that type, and used as a value of it. Where no proc type is expected its
    /// types cannot be read, which is reported; where another type is, its own type stands,
    /// which the caller reports as not fitting. A value read at load, a constant's, a
    /// parameter's default or a setting, takes its types the same way.
    pub(super) fn generic_value(
        &mut self,
        sc: &Scope<'a>,
        decl: &'a ast::Decl,
        expr: &Expr,
        expected: Option<&Type>,
    ) -> Type {
        let shown = self.text(sc.file, expr.span);
        // A proc read in its own defaults is `Unknown`, as a proc value is there.
        if self.sig_building.contains(&key(decl)) {
            return Type::Unknown;
        }
        let sig = self.proc_sig(decl);
        let owner = sig.vars[0].owner;
        let own = Type::Proc(self.proc_type(decl));
        let want = match expected.map(Type::non_nil) {
            Some(Type::Unknown | Type::Never) => return Type::Unknown,
            Some(want @ Type::Proc(_)) => want,
            Some(_) => return own,
            None => {
                let names: Vec<&str> = sig.vars.iter().map(|var| var.name.as_str()).collect();
                // A constant and a setting have no annotation of their own, and an untyped
                // parameter takes its default's type.
                let hint = match sc.site {
                    Site::Code => format!(
                        "pass {shown} where a proc type is expected, as in list.map(names, \
                         {shown}), or give the local a proc type"
                    ),
                    Site::Default => {
                        "give the parameter a proc type with every type parameter in it".to_owned()
                    }
                    Site::LoadTime | Site::Setting => format!(
                        "put {shown} where a proc type is written, such as a struct field of one"
                    ),
                };
                self.push(sc.file, unread(expr.span, shown, &names).hint(hint));
                return Type::Unknown;
            }
        };
        // A proc type part of which is reported already reads nothing more.
        if want.names_unknown() {
            return Type::Unknown;
        }
        let mut types = vec![None; sig.vars.len()];
        unify(&own, want, owner, &mut types);
        let missing: Vec<&str> = sig
            .vars
            .iter()
            .zip(&types)
            .filter(|(_, ty)| ty.is_none())
            .map(|(var, _)| var.name.as_str())
            .collect();
        if !missing.is_empty() {
            self.push(
                sc.file,
                unread(expr.span, shown, &missing).hint(format!(
                    "write the proc type it is passed as with every type parameter in it, or \
                     call {shown} from a proc of your own and pass that"
                )),
            );
            return Type::Unknown;
        }
        self.record_generic_use(sc.file, expr.span, decl, &types);
        match own.subst(owner, &types) {
            Type::Proc(instance) => {
                if !self.used_as_value(sc.file, expr.span, decl, &instance) {
                    return Type::Unknown;
                }
                Type::Proc(instance)
            }
            other => other,
        }
    }

    /// The type of proc `decl`, which takes type parameters, passed by its name `arg` to
    /// a `list` or `fn` call for a proc whose one parameter takes `input` (§8.7, §14.24): its first
    /// parameter's type read as `input`, and its types read off that. Where `input` is
    /// not known, or a type is not read off it, that is reported, and `None`.
    pub(super) fn generic_fit(
        &mut self,
        sc: &Scope<'a>,
        decl: &'a ast::Decl,
        arg: &Expr,
        input: Option<&Type>,
    ) -> Option<Type> {
        let sig = self.proc_sig(decl);
        let owner = sig.vars[0].owner;
        let own = self.proc_type(decl);
        let mut types = vec![None; sig.vars.len()];
        let first = own.params.iter().find(|param| !param.named_only);
        if let (Some(input), Some(first)) = (input, first) {
            unify(&first.ty, input, owner, &mut types);
        }
        let shown = self.text(sc.file, arg.span);
        let missing: Vec<&str> = sig
            .vars
            .iter()
            .zip(&types)
            .filter(|(_, ty)| ty.is_none())
            .map(|(var, _)| var.name.as_str())
            .collect();
        if !missing.is_empty() {
            self.push(
                sc.file,
                unread(arg.span, shown, &missing).hint(format!(
                    "call {shown} from a proc of your own, with its types written out, and \
                     pass that"
                )),
            );
            return None;
        }
        self.record_generic_use(sc.file, arg.span, decl, &types);
        let instance = Type::Proc(own).subst(owner, &types);
        if let Type::Proc(sig) = &instance {
            if !self.used_as_value(sc.file, arg.span, decl, sig) {
                return None;
            }
        }
        Some(instance)
    }

    /// Reports `decl`, a proc named at `span` where a proc with every type known is
    /// wanted, as taking type parameters: `what` takes none, and `hint` says what to pass.
    pub(super) fn takes_types(
        &mut self,
        sc: &Scope<'a>,
        decl: &ast::Decl,
        span: Span,
        what: &str,
        hint: String,
    ) {
        let message = takes_types_message(what, decl);
        self.push(sc.file, Diagnostic::error(span, message).hint(hint));
    }

    /// The type of proc `decl`, which takes type parameters, named at `expr` of `file` as the
    /// code of a slot whose signature is `want` (§8.7, §12.6): its own type with each type
    /// parameter read off `want`, one `want` does not give `Unknown`, and the names of those
    /// it does not. A signature part of which is reported already leaves none to report.
    /// Whether that type fits `want` is for the caller to judge.
    pub(super) fn generic_slot(
        &mut self,
        file: FileId,
        expr: &Expr,
        decl: &'a ast::Decl,
        want: &Arc<ProcSig>,
    ) -> (Arc<ProcSig>, Vec<String>) {
        let sig = self.proc_sig(decl);
        let owner = sig.vars[0].owner;
        let own = self.proc_type(decl);
        let want = Type::Proc(Arc::clone(want));
        let mut types = vec![None; sig.vars.len()];
        unify(&Type::Proc(Arc::clone(&own)), &want, owner, &mut types);
        let missing = if want.names_unknown() {
            Vec::new()
        } else {
            sig.vars
                .iter()
                .zip(&types)
                .filter(|(_, ty)| ty.is_none())
                .map(|(var, _)| var.name.clone())
                .collect()
        };
        self.record_generic_use(file, expr.span, decl, &types);
        let filled: Vec<Option<Type>> = types
            .into_iter()
            .map(|ty| Some(ty.unwrap_or(Type::Unknown)))
            .collect();
        let instance = match Type::Proc(Arc::clone(&own)).subst(owner, &filled) {
            Type::Proc(instance) => instance,
            _ => own,
        };
        (instance, missing)
    }

    /// Reports the type parameters `missing` of the proc named at `expr` of `file` as the
    /// code of slot `slot` as read from nothing: a slot's signature gives only the types the
    /// proc's parameters and returns name (§8.7, §12.6).
    pub(super) fn unread_in_slot(
        &mut self,
        file: FileId,
        expr: &Expr,
        slot: &str,
        missing: &[String],
    ) {
        let missing: Vec<&str> = missing.iter().map(String::as_str).collect();
        let shown = self.text(file, expr.span);
        let (are, them) = if missing.len() == 1 {
            ("is", "it")
        } else {
            ("are", "them")
        };
        let hint = format!(
            "{} {are} in none of {shown}'s parameters or returns, so {slot} cannot give {them}: \
             drop {them} from the brackets",
            and_list(&missing)
        );
        self.push(file, unread(expr.span, shown, &missing).hint(hint));
    }
}
