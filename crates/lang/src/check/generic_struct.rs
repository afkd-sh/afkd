//! Structs that take type parameters (lang-v2 §5.8), `Box[T] :: struct { value: T }`. Where
//! a type is written such a struct is written with its types, `Box[int]`, and a literal
//! reads them from the brackets after its name, `Bag[int]{ items: [ ] }`, then from the type
//! expected where it stands, then from its fields' values, as a proc's call reads its own
//! (§8.7). A struct holds itself only with its own type parameters, so no type it names
//! grows without end.

use std::collections::HashMap;
use std::ptr;

use super::generic::Reading;
use super::instance::{MAX_TYPE_DEPTH, MAX_TYPE_PARTS};
use super::{and_list, key, Checker, DeclKey, Scope};
use crate::ast::{self, QName, TypeKind};
use crate::diag::{Diagnostic, Span};
use crate::package::FileId;
use crate::types::{type_vars, Type};

/// How many structs, each with its types, the walk that looks for a struct holding itself
/// visits at most (§5.8): as many as a load builds instances (§8.7). A struct whose fields
/// reach more is refused, since a walk cut short could miss types that grow without end.
const MAX_HELD_VISITS: usize = 1024;

/// Why a struct's fields would make types without end (§5.8).
#[derive(Clone)]
pub(super) enum Held {
    /// It reaches itself with a type that holds its own type parameter, `Weird[list[T]]`.
    Itself(Type),
    /// It reaches struct `through` with a type past the bound an instance's types keep,
    /// `grown` saying which: deeper than [`MAX_TYPE_DEPTH`] levels or made of more than
    /// [`MAX_TYPE_PARTS`] types.
    Past { through: String, grown: String },
    /// It reaches more than [`MAX_HELD_VISITS`] structs, each with its types.
    Many,
}

/// `Box takes 1 type: write Box[…]`, or of several `Pair takes 2 types: write Pair[…, …]`, at
/// `span`, for struct `shown` written with no types or another count of them.
fn takes_types(span: Span, shown: &str, count: usize) -> Diagnostic {
    let (noun, holes) = match count {
        1 => ("type", "…".to_owned()),
        n => ("types", vec!["…"; n].join(", ")),
    };
    Diagnostic::error(
        span,
        format!("{shown} takes {count} {noun}: write {shown}[{holes}]"),
    )
}

/// Each struct type `ty` holds, itself included, in its lists, maps, optionals, results,
/// proc types, replies and types, in order.
fn structs_in<'t>(ty: &'t Type, out: &mut Vec<&'t Type>) {
    match ty {
        Type::Struct { args, .. } => {
            out.push(ty);
            for arg in args {
                structs_in(arg, out);
            }
        }
        Type::List(item) | Type::Map(item) | Type::Optional(item) => structs_in(item, out),
        Type::Result(value, error) => {
            structs_in(value, out);
            structs_in(error, out);
        }
        Type::Agent(_, reply) | Type::Session(_, reply) => structs_in(reply, out),
        Type::Proc(sig) => {
            for param in &sig.params {
                structs_in(&param.ty, out);
            }
            for ret in &sig.rets {
                structs_in(ret, out);
            }
        }
        _ => {}
    }
}

impl<'a> Checker<'a> {
    /// The struct that takes type parameters `name` names in `file`, with the file it is
    /// declared in; `None` for any other name.
    pub(super) fn generic_struct(
        &self,
        file: FileId,
        name: &QName,
    ) -> Option<(&'a ast::Decl, FileId)> {
        let (_, decl) = self.resolved.decl_named(self.program, file, name)?;
        let ast::DeclValue::Struct(of) = &decl.value else {
            return None;
        };
        if of.type_params.is_empty() {
            return None;
        }
        let declared_in = match self.resolved.local(file, decl) {
            Some(local) => local.file,
            None => self.sites.get(&key(decl))?.file,
        };
        Some((decl, declared_in))
    }

    /// Reports each struct that takes type parameters written in type `ty`, in `file`, with
    /// no types or another count of them (§5.8).
    pub(super) fn struct_types(&mut self, file: FileId, ty: &ast::Type) {
        match &ty.kind {
            TypeKind::List(item) | TypeKind::Map(item) | TypeKind::Optional(item) => {
                self.struct_types(file, item);
            }
            TypeKind::Result(value, error) => {
                self.struct_types(file, value);
                self.struct_types(file, error);
            }
            TypeKind::Proc(sig) => {
                let params = sig.params.iter().filter_map(|p| p.ty.as_ref());
                for ty in params.chain(&sig.rets) {
                    self.struct_types(file, ty);
                }
            }
            TypeKind::Named(name) => {
                if let Some((decl, _)) = self.generic_struct(file, name) {
                    let shown = self.text(file, name.span);
                    let diag = takes_types(name.span, shown, decl.type_params().len());
                    self.push(file, diag);
                }
            }
            TypeKind::Applied { name, args } => {
                if let Some((decl, _)) = self.generic_struct(file, name) {
                    let count = decl.type_params().len();
                    if let (Some(first), Some(last)) = (args.first(), args.last()) {
                        if args.len() != count {
                            let shown = self.text(file, name.span);
                            let brackets = Span::new(first.span.start, last.span.end);
                            self.push(file, takes_types(brackets, shown, count));
                        }
                    }
                }
                for arg in args {
                    self.struct_types(file, arg);
                }
            }
            _ => {}
        }
    }

    /// What a literal of `ty`, the struct `name` names in `sc`, reads its types from when it
    /// takes type parameters (§5.8): the types `written` in its brackets, else the struct's
    /// types in `expected`, each still `None` until a field's value gives it; with `ty` as
    /// declared, its own type parameters standing for those types. `None` for a struct that
    /// takes none, whose brackets are reported.
    pub(super) fn literal_reading(
        &mut self,
        sc: &Scope<'a>,
        name: &QName,
        written: &[ast::Type],
        ty: &Type,
        expected: Option<&Type>,
    ) -> Option<(Reading, Type)> {
        let shown = self.text(sc.file, name.span);
        let Some((decl, file)) = self.generic_struct(sc.file, name) else {
            if let (Some(first), Some(last), Type::Struct { .. }) =
                (written.first(), written.last(), ty)
            {
                let brackets = Span::new(first.span.start, last.span.end);
                self.push(
                    sc.file,
                    Diagnostic::error(brackets, format!("{shown} takes no type in brackets"))
                        .hint(format!("drop the brackets: {shown}{{ … }}")),
                );
            }
            return None;
        };
        let vars = type_vars(file, decl);
        let owner = vars.first()?.owner;
        let Type::Struct {
            pkg, name, local, ..
        } = ty
        else {
            return None;
        };
        let declared = Type::Struct {
            pkg: pkg.clone(),
            name: name.clone(),
            local: *local,
            args: vars.iter().cloned().map(Type::Var).collect(),
        };
        let mut types = vec![None; vars.len()];
        if let (Some(first), Some(last)) = (written.first(), written.last()) {
            if written.len() == vars.len() {
                for (slot, ty) in types.iter_mut().zip(written) {
                    let before = self.diags.len();
                    self.written_type_faults(sc.file, ty);
                    *slot = Some(if self.diags.len() > before {
                        Type::Unknown
                    } else {
                        self.written_type(sc.file, ty)
                    });
                }
            } else {
                let noun = if vars.len() == 1 { "type" } else { "types" };
                let names: Vec<&str> = vars.iter().map(|var| var.name.as_str()).collect();
                self.push(
                    sc.file,
                    Diagnostic::error(
                        Span::new(first.span.start, last.span.end),
                        format!(
                            "{shown} takes {} {noun} in its brackets, found {}",
                            vars.len(),
                            written.len()
                        ),
                    )
                    .hint(format!(
                        "write one type for each of {}, in order",
                        and_list(&names)
                    )),
                );
                types = vec![Some(Type::Unknown); vars.len()];
            }
        } else if let Some(Type::Struct { args, .. }) = expected
            .map(Type::non_nil)
            .filter(|want| want.same_struct(ty))
        {
            for (slot, arg) in types.iter_mut().zip(args) {
                if !arg.names_unknown() {
                    *slot = Some(arg.clone());
                }
            }
        }
        Some((Reading { owner, types }, declared))
    }

    /// The type of a literal of `declared`, the struct `name` names in `sc` as it declares
    /// it, once its fields are checked: its types as `reading` read them. One read from
    /// nothing is reported, and `Unknown`.
    pub(super) fn literal_type(
        &mut self,
        sc: &Scope<'a>,
        name: &QName,
        declared: &Type,
        reading: Reading,
    ) -> Type {
        let Reading { owner, types } = reading;
        let Type::Struct { args, .. } = declared else {
            return Type::Unknown;
        };
        let missing: Vec<&str> = args
            .iter()
            .zip(&types)
            .filter(|(_, ty)| ty.is_none())
            .filter_map(|(var, _)| match var {
                Type::Var(var) => Some(var.name.as_str()),
                _ => None,
            })
            .collect();
        if !missing.is_empty() {
            let shown = self.text(sc.file, name.span);
            let message = match missing.as_slice() {
                [one] => format!("cannot tell which type {one} of {shown} is"),
                _ => format!(
                    "cannot tell which types {} of {shown} are",
                    and_list(&missing)
                ),
            };
            let it = if missing.len() == 1 { "it" } else { "them" };
            let holes = vec!["str"; args.len()].join(", ");
            self.push(
                sc.file,
                Diagnostic::error(name.span, message).hint(format!(
                    "write {it} in brackets, {shown}[{holes}]{{ … }}, or give the local it goes \
                     to a type"
                )),
            );
        }
        let filled: Vec<Option<Type>> = types
            .into_iter()
            .map(|ty| Some(ty.unwrap_or(Type::Unknown)))
            .collect();
        declared.subst(owner, &filled)
    }

    /// Where struct `decl`, declared in `file`, would make types without end (§5.8): the
    /// field of its own that leads there, and why, as
    /// `Weird[T] :: struct { next: Weird[list[T]]? }` holds `Weird[list[T]]`; `None` for one
    /// whose fields keep their types within the bounds an instance's keep. Read once.
    pub(super) fn holds_itself(&self, decl: &'a ast::Decl, file: FileId) -> Option<(Span, Held)> {
        let at: DeclKey = decl;
        if let Some(found) = self.held_itself.borrow().get(&at) {
            return found.clone();
        }
        let found = self.find_held_itself(decl, file);
        self.held_itself.borrow_mut().insert(at, found.clone());
        found
    }

    /// [`holds_itself`](Self::holds_itself), walked: from each field of `decl`, every struct
    /// its type names, with its types, and each of theirs in turn, each once, a struct
    /// already found to make types without end left to its own report. The walk keeps a
    /// stack of its own rather than calling itself, so a long chain of structs costs no stack.
    fn find_held_itself(&self, decl: &'a ast::Decl, file: FileId) -> Option<(Span, Held)> {
        let ast::DeclValue::Struct(of) = &decl.value else {
            return None;
        };
        let owner = type_vars(file, decl).first()?.owner;
        // Each struct reached, with each list of types it was reached with.
        let mut seen: HashMap<DeclKey, Vec<Vec<Type>>> = HashMap::new();
        let mut visits = 0;
        let mut stack: Vec<(Span, Type)> = Vec::new();
        for field in &of.fields {
            if let Some(written) = &field.ty {
                stack.push((written.span, self.written_type(file, written)));
            }
        }
        while let Some((origin, ty)) = stack.pop() {
            let mut found = Vec::new();
            structs_in(&ty, &mut found);
            for held in found {
                let Type::Struct {
                    pkg,
                    name,
                    local,
                    args,
                } = held
                else {
                    continue;
                };
                let Some((other, other_file)) = self.type_decl(pkg, name, *local) else {
                    continue;
                };
                if ptr::eq(other, decl) {
                    // Its own type parameters, as they are or swapped, keep its types; one
                    // inside another type grows them.
                    let grows = args
                        .iter()
                        .any(|arg| arg.has_vars_of(owner) && !matches!(arg, Type::Var(_)));
                    if grows {
                        return Some((origin, Held::Itself(held.clone())));
                    }
                    continue;
                }
                let grown = if args.iter().any(|arg| arg.holds_deeper_than(MAX_TYPE_DEPTH)) {
                    Some(format!(
                        "a type that nests deeper than {MAX_TYPE_DEPTH} levels"
                    ))
                } else if args.iter().any(|arg| arg.holds_more_than(MAX_TYPE_PARTS)) {
                    Some(format!("a type made of more than {MAX_TYPE_PARTS} types"))
                } else {
                    None
                };
                if let Some(grown) = grown {
                    let through = other.name.name.clone();
                    return Some((origin, Held::Past { through, grown }));
                }
                let at: DeclKey = other;
                let refused = matches!(self.held_itself.borrow().get(&at), Some(Some(_)));
                let reached = seen.entry(at).or_default();
                if refused || reached.contains(args) {
                    continue;
                }
                visits += 1;
                if visits > MAX_HELD_VISITS {
                    return Some((origin, Held::Many));
                }
                reached.push(args.clone());
                let ast::DeclValue::Struct(fields) = &other.value else {
                    continue;
                };
                let other_owner = (other_file, other.name.span.start);
                let types: Vec<Option<Type>> = args.iter().cloned().map(Some).collect();
                for field in &fields.fields {
                    if let Some(written) = &field.ty {
                        let ty = self.written_type(other_file, written);
                        stack.push((origin, ty.subst(other_owner, &types)));
                    }
                }
            }
        }
        None
    }

    /// Reports struct `decl`, declared in `file`, when its fields would make types without
    /// end (§5.8).
    pub(super) fn report_held_itself(&mut self, decl: &'a ast::Decl, file: FileId) {
        let Some((span, held)) = self.holds_itself(decl, file) else {
            return;
        };
        let shown = &decl.name.name;
        let params: Vec<&str> = decl.type_params().iter().map(|p| p.name.as_str()).collect();
        let diag = match held {
            Held::Itself(held) => {
                Diagnostic::error(span, format!("{shown} holds itself as {held}")).hint(format!(
                    "a struct holds itself with its own type parameters, {shown}[{}]",
                    params.join(", ")
                ))
            }
            Held::Past { through, grown } => {
                Diagnostic::error(span, format!("{shown} reaches {through} with {grown}")).hint(
                    "hold a struct with types that do not grow at each step, such as its own \
                     type parameters",
                )
            }
            Held::Many => Diagnostic::error(
                span,
                format!("{shown} reaches more than {MAX_HELD_VISITS} structs, each with its types"),
            )
            .hint(
                "hold fewer structs in its fields, or hold them with the types it is given \
                 rather than new ones built from them",
            ),
        };
        self.push(file, diag);
    }
}
