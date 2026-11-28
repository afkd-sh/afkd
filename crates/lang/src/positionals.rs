//! The `too-many-positionals` lint (reference §16.4): a proc, or a proc type, that a config
//! writes takes at most [`MAX_POSITIONALS`] positional parameters, since a call names none of
//! them (§6.2). A `~` parameter is never counted, and a defaulted positional one is. A proc
//! type is counted as a proc is, so a proc that fits a proc type fits the rule too.
//!
//! A slot written in place is its kind's or its schema's, which sets its signature, so its
//! parameters are not counted. A named proc a slot names is the config's own, and is.

use crate::ast::{File, Ident, Proc, Type, TypeKind};
use crate::diag::{Diagnostic, Lint, Span};
use crate::proc_walk::{self, ProcVisitor};

/// The most positional parameters a proc or a proc type takes, as `slice(xs, start, end)`
/// does. Past that, a call's order is a guess.
const MAX_POSITIONALS: usize = 3;

/// Every proc and proc type in `file` that takes more than [`MAX_POSITIONALS`] positional
/// parameters, in source order. A proc's finding is at its name, and a proc type's at the
/// name it is the type of: an alias's, a parameter's, a field's or a local's.
#[must_use]
pub(crate) fn check(file: &File) -> Vec<Diagnostic> {
    let mut found = Found(Vec::new());
    proc_walk::walk(file, &mut found);
    found.0
}

/// The findings so far, gathered as the walk reaches each proc and type.
struct Found(Vec<Diagnostic>);

impl ProcVisitor for Found {
    fn proc(&mut self, name: &Ident, proc: &Proc) {
        let positionals = proc
            .params
            .iter()
            .filter(|p| p.named_only.is_none())
            .count();
        if positionals > MAX_POSITIONALS {
            too_many(&mut self.0, &named(name), positionals, name.span);
        }
    }

    fn ty(&mut self, ty: &Type, name: Option<&Ident>) {
        type_procs(&mut self.0, ty, name);
    }
}

/// The proc types in `ty`, which is the type of `name` where it has one. A `?` keeps the
/// name, and a type nested in a list, a map, a result or a type argument has none.
fn type_procs(found: &mut Vec<Diagnostic>, ty: &Type, name: Option<&Ident>) {
    match &ty.kind {
        TypeKind::Optional(inner) => type_procs(found, inner, name),
        TypeKind::List(inner) => type_procs(found, inner, None),
        TypeKind::Map(one, other) | TypeKind::Result(one, other) => {
            type_procs(found, one, None);
            type_procs(found, other, None);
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
        | TypeKind::Discard
        | TypeKind::Error => {}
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
