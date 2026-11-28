//! Type aliases in messages (reference §2.14): a mismatch names the type its place wants as
//! the code wrote it, the alias where an alias was written, `Slot[int]` for one written with
//! its types, with a note under it for each alias that writes out the type it stands for and
//! where it is declared. A struct literal and an enum member written through an alias name it
//! the same way.

use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;

use super::{key, Checker, Scope, Why};
use crate::ast::{self, DeclValue, TypeKind};
use crate::diag::{Diagnostic, LabelKind, Span};
use crate::package::FileId;
use crate::parser::{MAP_TYPE, RESULT_TYPE};
use crate::types::Type;

/// Each written type, by where it is written, as a mismatch shows it: `None` for one that
/// names no alias.
pub(super) type ShownTypes = HashMap<(FileId, Span), Option<Rc<Shown>>>;

/// A written type that names an alias, as a message shows it.
#[derive(Debug)]
pub(super) struct Shown {
    /// The type as written: `Step`, `list[Step]`.
    pub(super) text: String,
    /// The type as written, under `?`: `Step?`, `(proc(dirs: Paths) -> bool)?`.
    pub(super) optional: String,
    /// One note per alias it names, in the order they are written:
    /// `Step is proc(cmd: str) -> bool (daemon.afk:2)`.
    pub(super) notes: Vec<String>,
}

/// A type as a message names it: the alias the code wrote, with a note on what it is, or
/// the type as it shows.
#[derive(Debug)]
pub(super) struct ShownName {
    /// The type as the message names it: `Pal`, `Pt`.
    text: String,
    /// The note under the message for the alias it names, if any.
    note: Option<String>,
}

impl ShownName {
    /// `diag`, a message that names this type, with the alias's note under it, ahead of
    /// its hints, as a mismatch writes it.
    pub(super) fn noted(&self, mut diag: Diagnostic) -> Diagnostic {
        let Some(note) = &self.note else {
            return diag;
        };
        let hints = diag
            .labels
            .iter()
            .position(|label| label.kind == LabelKind::Hint)
            .unwrap_or(diag.labels.len());
        let mut hints = diag.labels.split_off(hints);
        diag = diag.note(note.clone());
        diag.labels.append(&mut hints);
        diag
    }
}

impl fmt::Display for ShownName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl<'a> Checker<'a> {
    /// Records how `ty`, written in `file`, is shown when it names an alias, once for each
    /// place a type is written.
    pub(super) fn record_shown(&self, file: FileId, ty: &ast::Type) {
        let at = (file, ty.span);
        if self.shown.borrow().contains_key(&at) {
            return;
        }
        let mut aliases = Vec::new();
        let shown = self.shown_type(file, ty, &mut aliases).map(|text| {
            let notes = aliases
                .into_iter()
                .filter_map(|(written, decl)| self.alias_note(&written, decl))
                .collect();
            let optional = optional(&ty.kind, &text);
            Rc::new(Shown {
                text,
                optional,
                notes,
            })
        });
        self.shown.borrow_mut().insert(at, shown);
    }

    /// How the type the place `why` names wants is shown, when its written type names an
    /// alias: a parameter's, a return's, a field's or a local's.
    pub(super) fn shown_for(&self, sc: &Scope<'a>, why: &Why<'_>) -> Option<Rc<Shown>> {
        let at = match why {
            Why::Param { param, .. } => (param.at?.0, param.ty_at?),
            Why::Return { at, .. } => (sc.file, *at),
            Why::Declared { at, .. } | Why::Field { at, .. } => *at,
            Why::Plain
            | Why::Setting { .. }
            | Why::PluginField { .. }
            | Why::Branch { .. }
            | Why::Jailed => return None,
        };
        self.shown.borrow().get(&at).cloned().flatten()
    }

    /// Type `ty`, named at `shown` of `file` by the head of a struct literal or the root of
    /// an enum member, as a message names it. `written` is the declaration the code wrote
    /// there: when it is an alias, the message names the alias, `Pal`, with the note `Pal is
    /// Pt (daemon.afk:6)`.
    pub(super) fn shown_name(
        &self,
        file: FileId,
        shown: Span,
        written: Option<&'a ast::Decl>,
        ty: &Type,
    ) -> ShownName {
        let text = self.text(file, shown);
        match written.and_then(|decl| self.alias_note(text, decl)) {
            Some(note) => ShownName {
                text: text.to_owned(),
                note: Some(note),
            },
            None => ShownName {
                text: ty.to_string(),
                note: None,
            },
        }
    }

    /// Type `ty`, named by the head `name` of a struct literal written in `file`, as a message
    /// names it ([`Self::shown_name`]). Built where a message needs it, not for each literal.
    pub(super) fn literal_shown(&self, file: FileId, name: &ast::QName, ty: &Type) -> ShownName {
        let written = self.resolved.decl_written(self.program, file, name);
        self.shown_name(file, name.span, written.map(|(_, decl)| decl), ty)
    }

    /// `ty`, written in `file`, as written, when it names an alias; `None` when it names
    /// none, as the checked type shows it then. Each alias it names is pushed to `aliases`
    /// once, with how it is written.
    fn shown_type(
        &self,
        file: FileId,
        ty: &ast::Type,
        aliases: &mut Vec<(String, &'a ast::Decl)>,
    ) -> Option<String> {
        match &ty.kind {
            TypeKind::Named(name) => {
                let (_, decl) = self.resolved.decl_written(self.program, file, name)?;
                if !matches!(decl.value, DeclValue::Alias(_)) {
                    return None;
                }
                let written = self.text(file, name.span).to_owned();
                noted(aliases, &written, decl);
                Some(written)
            }
            TypeKind::List(item) => self
                .shown_type(file, item, aliases)
                .map(|item| format!("list[{item}]")),
            // A map's key and value, or a result's value and error, each as written when it
            // names an alias and as checked otherwise.
            TypeKind::Map(one, other) | TypeKind::Result(one, other) => {
                let shown_one = self.shown_type(file, one, aliases);
                let shown_other = self.shown_type(file, other, aliases);
                if shown_one.is_none() && shown_other.is_none() {
                    return None;
                }
                let one = shown_one.unwrap_or_else(|| self.checked(file, one));
                let other = shown_other.unwrap_or_else(|| self.checked(file, other));
                let word = match ty.kind {
                    TypeKind::Map(..) => MAP_TYPE,
                    _ => RESULT_TYPE,
                };
                Some(format!("{word}[{one}, {other}]"))
            }
            TypeKind::Optional(inner) => {
                let shown = self.shown_type(file, inner, aliases)?;
                Some(optional(&inner.kind, &shown))
            }
            TypeKind::Applied { name, args } => {
                // A type alias written with its types is named as written (§5.12).
                let alias = self
                    .resolved
                    .decl_written(self.program, file, name)
                    .map(|(_, decl)| decl)
                    .filter(|decl| {
                        matches!(&decl.value, DeclValue::Alias(alias) if !alias.type_params.is_empty())
                    });
                if let Some(decl) = alias {
                    noted(aliases, self.text(file, name.span), decl);
                }
                let shown: Vec<Option<String>> = args
                    .iter()
                    .map(|arg| self.shown_type(file, arg, aliases))
                    .collect();
                if alias.is_none() && shown.iter().all(Option::is_none) {
                    return None;
                }
                let args: Vec<String> = shown
                    .into_iter()
                    .zip(args)
                    .map(|(shown, arg)| shown.unwrap_or_else(|| self.checked(file, arg)))
                    .collect();
                Some(format!(
                    "{}[{}]",
                    self.text(file, name.span),
                    args.join(", ")
                ))
            }
            TypeKind::Proc(sig) => self.shown_proc(file, sig, aliases),
            TypeKind::Int
            | TypeKind::Float
            | TypeKind::Bool
            | TypeKind::String
            | TypeKind::Duration
            | TypeKind::Never
            | TypeKind::Nil
            | TypeKind::Discard
            | TypeKind::Error => None,
        }
    }

    /// Proc type `sig`, written in `file`, as written, when it names an alias: written as
    /// the checked type shows a proc type, `proc(~name: T = _) -> R`.
    fn shown_proc(
        &self,
        file: FileId,
        sig: &ast::ProcType,
        aliases: &mut Vec<(String, &'a ast::Decl)>,
    ) -> Option<String> {
        let types: Vec<Option<&ast::Type>> = sig
            .params
            .iter()
            .map(|param| param.ty.as_ref())
            .chain(sig.rets.iter().map(Some))
            .collect();
        let mut named = false;
        let mut shown: Vec<String> = types
            .iter()
            .map(|ty| {
                let Some(ty) = ty else {
                    return Type::Unknown.to_string();
                };
                let written = self.shown_type(file, ty, aliases);
                named |= written.is_some();
                written.unwrap_or_else(|| self.checked(file, ty))
            })
            .collect();
        if !named {
            return None;
        }
        let rets = shown.split_off(sig.params.len());
        let params: Vec<String> = sig
            .params
            .iter()
            .zip(shown)
            .map(|(param, ty)| {
                let tilde = if param.named_only.is_some() { "~" } else { "" };
                let default = if param.default.is_some() { " = _" } else { "" };
                format!("{tilde}{}: {ty}{default}", param.name.name)
            })
            .collect();
        let rets = match rets.as_slice() {
            [] => String::new(),
            [ret] => format!(" -> {ret}"),
            rets => format!(" -> ({})", rets.join(", ")),
        };
        Some(format!("proc({}){rets}", params.join(", ")))
    }

    /// The checked type of `ty`, written in `file`, as a message shows it.
    fn checked(&self, file: FileId, ty: &ast::Type) -> String {
        Type::from_ast(ty, &|name, args| self.written_named(file, name, args)).to_string()
    }

    /// The note under a mismatch for alias `decl`, written as `written`: `Step is
    /// proc(cmd: str) -> bool (daemon.afk:2)`, and for one that takes type parameters
    /// `Slot[T] is Box[T] (daemon.afk:4)`.
    fn alias_note(&self, written: &str, decl: &'a ast::Decl) -> Option<String> {
        let DeclValue::Alias(alias) = &decl.value else {
            return None;
        };
        let file = self.sites.get(&key(decl))?.file;
        let ty = self.alias_type(decl, alias);
        let params: Vec<&str> = alias.type_params.iter().map(|p| p.name.as_str()).collect();
        let written = match params.as_slice() {
            [] => written.to_owned(),
            params => format!("{written}[{}]", params.join(", ")),
        };
        Some(format!(
            "{written} is {ty} {}",
            self.at(file, decl.name.span)
        ))
    }
}

/// Pushes alias `decl`, written as `written`, to `aliases` unless it is there already.
fn noted<'a>(aliases: &mut Vec<(String, &'a ast::Decl)>, written: &str, decl: &'a ast::Decl) {
    if !aliases.iter().any(|(_, seen)| std::ptr::eq(*seen, decl)) {
        aliases.push((written.to_owned(), decl));
    }
}

/// `shown`, a written type of kind `kind` as written, under `?`. `?` binds to the nearest
/// type, so a proc type that returns something is parenthesized, as the checked type shows
/// it: `(proc() -> Paths)?`.
fn optional(kind: &TypeKind, shown: &str) -> String {
    match kind {
        TypeKind::Proc(sig) if !sig.rets.is_empty() => format!("({shown})?"),
        _ => format!("{shown}?"),
    }
}
