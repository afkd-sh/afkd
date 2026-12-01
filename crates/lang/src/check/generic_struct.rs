//! Structs that take type parameters (reference §2.5), `Box[T] :: struct { value: T }`, and
//! type aliases that take them (§2.14), `Slot[T] :: Box[T]`. Where a type is written either
//! is written with its types, `Box[int]`, `Slot[int]`, and a literal reads a struct's from the
//! brackets after its name, `Bag[int]{ items: [ ] }`, then from the type expected where it
//! stands, then from its fields' values, as a proc's call reads its own (§6.7). A struct holds
//! itself only with its own type parameters, and an alias's type stays within an instance's
//! bounds, so no type either names grows without end.

use std::collections::HashMap;
use std::ptr;

use super::generic::Reading;
use super::instance::{MAX_TYPE_DEPTH, MAX_TYPE_PARTS};
use super::{and_list, key, Checker, DeclKey, Scope};
use crate::ast::{self, QName, TypeKind};
use crate::diag::{Diagnostic, Span};
use crate::package::FileId;
use crate::resolve::named_in;
use crate::types::{type_vars, unify, Type};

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

/// `a type made of more than 256 types` when `ty` is, the one bound an alias's type keeps,
/// as written and with the types it is given (§5.12): a chain of aliases makes a type grow
/// faster than its text only in its parts, and a type has as many parts as levels at least,
/// so a deep type written through an alias loads as it does written out; `None` within it.
pub(super) fn past_parts(ty: &Type) -> Option<String> {
    ty.holds_more_than(MAX_TYPE_PARTS)
        .then(|| format!("a type made of more than {MAX_TYPE_PARTS} types"))
}

/// `<shown> is <grown>` at `span`, for a type written there, `shown`, that an alias makes
/// past an instance's bounds, `grown` saying which (§5.12).
fn grown_past(span: Span, shown: &str, grown: &str) -> Diagnostic {
    Diagnostic::error(span, format!("{shown} is {grown}"))
        .hint("write a smaller type, or alias types that do not grow at each step")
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
        Type::List(item) | Type::Optional(item) => structs_in(item, out),
        Type::Map(one, other) | Type::Result(one, other) => {
            structs_in(one, out);
            structs_in(other, out);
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
        let decl = self.type_decl_named(file, name)?;
        let ast::DeclValue::Struct(of) = &decl.value else {
            return None;
        };
        if of.type_params.is_empty() {
            return None;
        }
        Some((decl, self.decl_file(file, decl)?))
    }

    /// The declaration type `name`, written in `file`, names, an alias of one by its name
    /// as that one; `None` where `name` is a type parameter, which a name reads before any
    /// type of its name (§8.7).
    fn type_decl_named(&self, file: FileId, name: &QName) -> Option<&'a ast::Decl> {
        if self.resolved.type_vars.contains_key(&(file, name.span)) {
            return None;
        }
        self.resolved
            .decl_named(self.program, file, name)
            .map(|(_, decl)| decl)
    }

    /// The file declaration `decl`, named in `file`, is declared in: a local one's, else
    /// its package's.
    pub(super) fn decl_file(&self, file: FileId, decl: &ast::Decl) -> Option<FileId> {
        match self.resolved.local(file, decl) {
            Some(local) => Some(local.file),
            None => Some(self.sites.get(&key(decl))?.file),
        }
    }

    /// The type alias that takes type parameters `name` names in `file` (§5.12), with the
    /// file it is declared in; `None` for any other name.
    pub(super) fn generic_alias(
        &self,
        file: FileId,
        name: &QName,
    ) -> Option<(&'a ast::Decl, &'a ast::AliasDecl, FileId)> {
        let decl = self.type_decl_named(file, name)?;
        let ast::DeclValue::Alias(alias) = &decl.value else {
            return None;
        };
        if alias.type_params.is_empty() {
            return None;
        }
        Some((decl, alias, self.decl_file(file, decl)?))
    }

    /// Type alias `decl`, declared in `declared_in` with type parameters, given the types
    /// `args` (§5.12): its type with them in place of its type parameters, each `Unknown`
    /// where they are not as many as it takes; the words of why it is not when that type would
    /// be made of more than [`MAX_TYPE_PARTS`] types. An alias's type is typed once, so a chain
    /// of aliases costs one step each.
    pub(super) fn alias_applied(
        &self,
        decl: &'a ast::Decl,
        alias: &'a ast::AliasDecl,
        declared_in: FileId,
        args: Vec<Type>,
    ) -> Result<Type, String> {
        let owner = (declared_in, decl.name.span.start);
        let types: Vec<Option<Type>> = if args.len() == alias.type_params.len() {
            args.into_iter().map(Some).collect()
        } else {
            vec![Some(Type::Unknown); alias.type_params.len()]
        };
        let ty = self.alias_type(decl, alias).subst(owner, &types);
        match past_parts(&ty) {
            Some(grown) => Err(grown),
            None => Ok(ty),
        }
    }

    /// Whether type `ty`, written in `file`, names an alias whose type
    /// [`alias_type`](Self::alias_type) made unknown as made of more than 256 types (§5.12).
    pub(super) fn names_grown(&self, file: FileId, ty: &ast::Type) -> bool {
        let mut names = Vec::new();
        named_in(ty, &mut names);
        let grown = self.alias_grown.borrow();
        names.iter().any(|name| {
            self.resolved
                .decl_written(self.program, file, name)
                .is_some_and(|(_, decl)| grown.contains(&key(decl)))
        })
    }

    /// The struct or type alias that takes type parameters `name` names in `file` (§5.8,
    /// §5.12); `None` for any other name.
    pub(super) fn generic_type(&self, file: FileId, name: &QName) -> Option<&'a ast::Decl> {
        self.generic_struct(file, name)
            .map(|(decl, _)| decl)
            .or_else(|| self.generic_alias(file, name).map(|(decl, ..)| decl))
    }

    /// Reports type alias `decl`'s type `alias`, in `file`, when it takes no type parameters
    /// and is a struct or an alias that takes them, named with none (§5.12), with the hint
    /// that writes its own; the rest of its type as any written type; and its type when it
    /// is made of more than 256 types, which [`alias_type`](Self::alias_type) makes unknown.
    pub(super) fn alias_decl_types(
        &mut self,
        file: FileId,
        decl: &'a ast::Decl,
        alias: &'a ast::AliasDecl,
    ) {
        if let (true, TypeKind::Named(name)) = (alias.type_params.is_empty(), &alias.ty.kind) {
            if let Some(of) = self.generic_type(file, name) {
                let shown = self.text(file, name.span);
                let params: Vec<&str> = of.type_params().iter().map(|p| p.name.as_str()).collect();
                let params = params.join(", ");
                let own = &decl.name.name;
                let diag = takes_types(name.span, shown, of.type_params().len())
                    .hint(format!("write {own}[{params}] :: {shown}[{params}]"));
                self.push(file, diag);
                return;
            }
        }
        let before = self.diags.len();
        self.written_type_faults(file, &alias.ty);
        if self.diags.len() > before {
            return;
        }
        if let Some(grown) = past_parts(&self.written_type(file, &alias.ty)) {
            let shown = self.text(file, alias.ty.span);
            self.push(file, grown_past(alias.ty.span, shown, &grown));
        }
    }

    /// Reports each struct or type alias that takes type parameters written in type `ty`, in
    /// `file`, with no types or another count of them, or an alias whose type they would grow
    /// past an instance's bounds, and each alias that takes none written with types (§5.8,
    /// §5.12).
    pub(super) fn struct_types(&mut self, file: FileId, ty: &ast::Type) {
        match &ty.kind {
            TypeKind::List(item) | TypeKind::Optional(item) => self.struct_types(file, item),
            TypeKind::Map(one, other) | TypeKind::Result(one, other) => {
                self.struct_types(file, one);
                self.struct_types(file, other);
            }
            TypeKind::Proc(sig) => {
                let params = sig.params.iter().filter_map(|p| p.ty.as_ref());
                for ty in params.chain(&sig.rets) {
                    self.struct_types(file, ty);
                }
            }
            TypeKind::Named(name) => {
                if let Some(decl) = self.generic_type(file, name) {
                    let shown = self.text(file, name.span);
                    let diag = takes_types(name.span, shown, decl.type_params().len());
                    self.push(file, diag);
                }
            }
            TypeKind::Applied { name, args } => {
                if let (Some(first), Some(last)) = (args.first(), args.last()) {
                    let brackets = Span::new(first.span.start, last.span.end);
                    match self.generic_type(file, name) {
                        Some(decl) if args.len() != decl.type_params().len() => {
                            let shown = self.text(file, name.span);
                            let count = decl.type_params().len();
                            self.push(file, takes_types(brackets, shown, count));
                        }
                        Some(_) => self.alias_grows(file, ty, name),
                        None => self.alias_takes_none(file, name, brackets),
                    }
                }
                for arg in args {
                    self.struct_types(file, arg);
                }
            }
            _ => {}
        }
    }

    /// Whether the brackets after type `name`, written in `file`, hold its types rather than
    /// a reply type (§5.8, §5.12, §9.3): it is a struct or a type alias, but an alias of an
    /// agent or session type, which takes a reply type as the type does.
    pub(super) fn brackets_hold_types(&self, file: FileId, name: &QName) -> bool {
        if self.generic_type(file, name).is_some() {
            return true;
        }
        match self.alias_as_written(file, name) {
            Some((decl, alias)) => !matches!(
                self.alias_type(decl, alias),
                Type::Agent(..) | Type::Session(..)
            ),
            None => false,
        }
    }

    /// The type alias `name`, written in `file`, names as written, `Job2` for `Job2 :: Job`
    /// rather than the struct it stands for; `None` for any other name, a type parameter's
    /// included (§8.7).
    pub(super) fn alias_as_written(
        &self,
        file: FileId,
        name: &QName,
    ) -> Option<(&'a ast::Decl, &'a ast::AliasDecl)> {
        if self.resolved.type_vars.contains_key(&(file, name.span)) {
            return None;
        }
        let (_, decl) = self.resolved.decl_written(self.program, file, name)?;
        match &decl.value {
            ast::DeclValue::Alias(alias) => Some((decl, alias)),
            _ => None,
        }
    }

    /// Reports `ty`, written in `file` as type alias `name` with its types, when the type it
    /// makes would grow past an instance's bounds (§8.7, §5.12).
    fn alias_grows(&mut self, file: FileId, ty: &ast::Type, name: &QName) {
        let Some((decl, alias, declared_in)) = self.generic_alias(file, name) else {
            return;
        };
        let TypeKind::Applied { args, .. } = &ty.kind else {
            return;
        };
        let args = args
            .iter()
            .map(|arg| self.written_type(file, arg))
            .collect();
        if let Err(grown) = self.alias_applied(decl, alias, declared_in, args) {
            let shown = self.text(file, ty.span);
            self.push(file, grown_past(ty.span, shown, &grown));
        }
    }

    /// Reports the `brackets` after type alias `name`, written in `file`, when it takes no
    /// type parameters: `Ints takes no types: it is Box[int]` (§5.12). An alias of an agent
    /// or session type takes its reply type there, as the type does (§9.3).
    fn alias_takes_none(&mut self, file: FileId, name: &QName, brackets: Span) {
        let Some((decl, alias)) = self.alias_as_written(file, name) else {
            return;
        };
        let named = self.alias_type(decl, alias);
        if matches!(named, Type::Agent(..) | Type::Session(..) | Type::Unknown) {
            return;
        }
        let shown = self.text(file, name.span);
        self.push(
            file,
            Diagnostic::error(brackets, format!("{shown} takes no types: it is {named}"))
                .hint(format!("drop the brackets: {shown}")),
        );
    }

    /// What a literal of `ty`, the struct `name` names in `sc`, reads its types from when it
    /// takes type parameters (§5.8): the types `written` in its brackets, else those the type
    /// `expected` gives, each still `None` until a field's value gives it; with the struct as
    /// declared, its own type parameters standing for those types. Through a type alias that
    /// takes type parameters (§5.12) they are the alias's own, read the same way, and the
    /// struct is the alias's type, written with them. `None` for a struct that takes none,
    /// whose brackets are reported.
    pub(super) fn literal_reading(
        &mut self,
        sc: &Scope<'a>,
        name: &QName,
        written: &[ast::Type],
        ty: &Type,
        expected: Option<&Type>,
    ) -> Option<(Reading, Type)> {
        // A literal with no brackets of a struct that takes no type parameters, named by a
        // word `named_type` found to be that struct, reads no types: the declaration is not
        // looked up again.
        if let (true, Type::Struct { args, .. }, [word]) =
            (written.is_empty(), ty, name.segments.as_slice())
        {
            let plain = self
                .named_structs
                .borrow()
                .get(&sc.file)
                .is_some_and(|names| names.contains_key(word.name.as_str()));
            if args.is_empty() && plain {
                return None;
            }
        }
        // The declaration is looked up once, where `generic_struct` and then `generic_alias`
        // would each look it up again.
        let found = self
            .type_decl_named(sc.file, name)
            .and_then(|decl| Some((decl, self.decl_file(sc.file, decl)?)));
        let (decl, file, declared) = match found {
            Some((decl, file)) => match &decl.value {
                ast::DeclValue::Struct(of) if !of.type_params.is_empty() => {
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
                        args: type_vars(file, decl).into_iter().map(Type::Var).collect(),
                    };
                    (decl, file, declared)
                }
                ast::DeclValue::Alias(alias) if !alias.type_params.is_empty() => {
                    let declared = self.alias_type(decl, alias);
                    if !matches!(declared, Type::Struct { .. }) {
                        return None;
                    }
                    (decl, file, declared)
                }
                _ => return self.literal_without_types(sc, name, written, ty),
            },
            None => return self.literal_without_types(sc, name, written, ty),
        };
        let owner = (file, decl.name.span.start);
        let params: Vec<&str> = decl.type_params().iter().map(|p| p.name.as_str()).collect();
        let shown = self.text(sc.file, name.span);
        let mut types = self
            .literal_written(sc, shown, written, &params)
            .unwrap_or_else(|| vec![None; params.len()]);
        if let Some(want) = expected.map(Type::non_nil) {
            let mut read = vec![None; params.len()];
            unify(&declared, want, owner, &mut read);
            for (slot, arg) in types.iter_mut().zip(read) {
                if slot.is_none() {
                    *slot = arg.filter(|arg| !arg.names_unknown());
                }
            }
        }
        Some((Reading { owner, types }, declared))
    }

    /// A literal of `ty`, the struct `name` names in `sc`, that takes no type parameters: the
    /// brackets written after it, if any, are reported. Always `None`.
    fn literal_without_types(
        &mut self,
        sc: &Scope<'a>,
        name: &QName,
        written: &[ast::Type],
        ty: &Type,
    ) -> Option<(Reading, Type)> {
        if let (Some(first), Some(last), Type::Struct { .. } | Type::PluginStruct { .. }) =
            (written.first(), written.last(), ty)
        {
            let shown = self.text(sc.file, name.span);
            let brackets = Span::new(first.span.start, last.span.end);
            self.push(
                sc.file,
                Diagnostic::error(brackets, format!("{shown} takes no type in brackets"))
                    .hint(format!("drop the brackets: {shown}{{ … }}")),
            );
        }
        None
    }

    /// The types `written` in a literal's brackets after `shown`, which takes the type
    /// parameters `params`, each by its place; every one `Unknown` for another count, which is
    /// reported, and `None` for no brackets.
    fn literal_written(
        &mut self,
        sc: &Scope<'a>,
        shown: &str,
        written: &[ast::Type],
        params: &[&str],
    ) -> Option<Vec<Option<Type>>> {
        let (first, last) = (written.first()?, written.last()?);
        if written.len() != params.len() {
            let noun = if params.len() == 1 { "type" } else { "types" };
            self.push(
                sc.file,
                Diagnostic::error(
                    Span::new(first.span.start, last.span.end),
                    format!(
                        "{shown} takes {} {noun} in its brackets, found {}",
                        params.len(),
                        written.len()
                    ),
                )
                .hint(format!(
                    "write one type for each of {}, in order",
                    and_list(params)
                )),
            );
            return Some(vec![Some(Type::Unknown); params.len()]);
        }
        let mut types = Vec::with_capacity(written.len());
        for ty in written {
            let before = self.diags.len();
            self.written_type_faults(sc.file, ty);
            types.push(Some(if self.diags.len() > before {
                Type::Unknown
            } else {
                self.written_type(sc.file, ty)
            }));
        }
        Some(types)
    }

    /// The type of a literal of `declared`, the struct `name` names in `sc` as it declares
    /// it, or the type of the alias it names, once its fields are checked: its types as
    /// `reading` read them. One read from nothing that `declared` holds is reported, and
    /// `Unknown`.
    pub(super) fn literal_type(
        &mut self,
        sc: &Scope<'a>,
        name: &QName,
        declared: &Type,
        reading: Reading,
    ) -> Type {
        let Reading { owner, types } = reading;
        let params = self
            .generic_type(sc.file, name)
            .map_or(&[][..], ast::Decl::type_params);
        let missing: Vec<&str> = params
            .iter()
            .zip(&types)
            .enumerate()
            .filter(|&(index, (_, ty))| ty.is_none() && declared.has_var_of(owner, index))
            .map(|(_, (param, _))| param.name.as_str())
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
            let holes = vec!["str"; params.len()].join(", ");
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
