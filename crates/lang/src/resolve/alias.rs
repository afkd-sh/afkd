//! Type aliases (lang-v2 §5.12): what an alias of a struct, enum or schema stands for where
//! a type name is looked up, and the check that no alias reaches itself.

use super::{Resolved, Resolver, Target};
use crate::ast::{self, DeclValue, QName, TypeKind};
use crate::diag::Diagnostic;
use crate::package::{FileId, Program};

impl<'p> Resolver<'p, '_> {
    /// [`literal_end`] of `decl` of `pkg`, found from `file`.
    pub(crate) fn literal_end(
        &self,
        file: FileId,
        pkg: &'p str,
        decl: &'p ast::Decl,
    ) -> Option<(&'p str, &'p ast::Decl)> {
        literal_end(
            (pkg, decl),
            file,
            |file, name| self.decl_written(file, name),
            |pkg, decl| self.top_file(pkg, decl),
        )
    }

    /// [`alias_end`] of `decl` of `pkg`, found from `file`.
    pub(crate) fn alias_end(
        &self,
        file: FileId,
        pkg: &'p str,
        decl: &'p ast::Decl,
    ) -> (&'p str, &'p ast::Decl) {
        alias_end(
            (pkg, decl),
            file,
            |file, name| self.decl_written(file, name),
            |pkg, decl| self.top_file(pkg, decl),
        )
    }

    /// `decl` of `pkg`, found from `file`, or the enum it names when it is an alias of one:
    /// what a member read off it reads, `Mood.yes` as `Verdict.yes`.
    pub(crate) fn enum_of(
        &self,
        file: FileId,
        pkg: &'p str,
        decl: &'p ast::Decl,
    ) -> (&'p str, &'p ast::Decl) {
        let end = self.alias_end(file, pkg, decl);
        if matches!(end.1.value, DeclValue::Enum(_)) {
            end
        } else {
            (pkg, decl)
        }
    }

    /// `target`, found from `file`, with the declaration it names read by
    /// [`enum_of`](Self::enum_of).
    pub(crate) fn enum_target(
        &self,
        file: FileId,
        target: Option<Target<'p>>,
    ) -> Option<Target<'p>> {
        match target {
            Some(Target::Decl { pkg, decl }) => {
                let (pkg, decl) = self.enum_of(file, pkg, decl);
                Some(Target::Decl { pkg, decl })
            }
            other => other,
        }
    }

    /// Reports alias `decl` of `pkg`, declared in `file`, when the aliases its type names
    /// lead back to it, as `alias cycle: A -> B -> A`. The search goes only through the
    /// aliases declared after it, so a cycle is reported once, at its first alias in source
    /// order. A struct, enum or schema on the way ends it: such a type may hold itself.
    pub(super) fn alias_cycle(&mut self, file: FileId, pkg: &'p str, decl: &'p ast::Decl) {
        let DeclValue::Alias(alias) = &decl.value else {
            return;
        };
        let start = (file, decl.name.span.start);
        let mut chain = vec![decl];
        let mut seen = Vec::new();
        if !self.reaches(decl, start, (file, pkg), &alias.ty, &mut chain, &mut seen) {
            return;
        }
        let names: Vec<&str> = chain
            .iter()
            .chain([&decl])
            .map(|decl| decl.name.name.as_str())
            .collect();
        self.push(
            file,
            Diagnostic::error(
                decl.name.span,
                format!("alias cycle: {}", names.join(" -> ")),
            )
            .hint(
                "an alias names a type that already exists; declare a struct for a type that \
                 holds itself",
            ),
        );
    }

    /// Whether type `ty`, written in `at`'s file of its package, names `start` through
    /// aliases declared at `start` or after it, each one it goes through pushed on `chain`.
    fn reaches(
        &self,
        start: &'p ast::Decl,
        from: (FileId, usize),
        at: (FileId, &'p str),
        ty: &ast::Type,
        chain: &mut Vec<&'p ast::Decl>,
        seen: &mut Vec<&'p ast::Decl>,
    ) -> bool {
        let mut names = Vec::new();
        named_in(ty, &mut names);
        for name in names {
            let Some((pkg, next)) = self.decl_written(at.0, name) else {
                continue;
            };
            let DeclValue::Alias(alias) = &next.value else {
                continue;
            };
            if std::ptr::eq(next, start) {
                return true;
            }
            let file = self.top_file(pkg, next).unwrap_or(at.0);
            let earlier = (file, next.name.span.start) < from;
            if earlier || seen.iter().any(|done| std::ptr::eq(*done, next)) {
                continue;
            }
            seen.push(next);
            chain.push(next);
            if self.reaches(start, from, (file, pkg), &alias.ty, chain, seen) {
                return true;
            }
            chain.pop();
        }
        false
    }
}

impl Resolved<'_> {
    /// [`alias_end`] of `decl` of `pkg`, found from `file` of `program`.
    pub(crate) fn alias_end<'r>(
        &'r self,
        program: &'r Program,
        file: FileId,
        pkg: &'r str,
        decl: &'r ast::Decl,
    ) -> (&'r str, &'r ast::Decl) {
        alias_end(
            (pkg, decl),
            file,
            |file, name| self.decl_written(program, file, name),
            |pkg, decl| {
                let declared = self.packages.get(pkg)?.names.get(&decl.name.name)?;
                std::ptr::eq(declared.decl, decl).then_some(declared.file)
            },
        )
    }

    /// [`Resolver::enum_of`] read off the finished tables.
    pub(crate) fn enum_of<'r>(
        &'r self,
        program: &'r Program,
        file: FileId,
        pkg: &'r str,
        decl: &'r ast::Decl,
    ) -> (&'r str, &'r ast::Decl) {
        let end = self.alias_end(program, file, pkg, decl);
        if matches!(end.1.value, DeclValue::Enum(_)) {
            end
        } else {
            (pkg, decl)
        }
    }
}

/// The declaration `at`, of a package and found from `file`, stands for: an alias whose type
/// is another declaration's bare name, `Job :: Check` or `Step :: shared.Step`, is followed to
/// the first that is not such an alias, each name read in its alias's own file. Anything else,
/// an alias that takes type parameters, which is a type of its own whatever it names (§5.12),
/// and an alias in a cycle, which is reported apart, is itself. `named` reads a name in a file,
/// an alias as it is, and `top_file` the file a top-level declaration is in; a local one is in
/// the file it was found from.
fn alias_end<'r>(
    mut at: (&'r str, &'r ast::Decl),
    mut file: FileId,
    named: impl Fn(FileId, &QName) -> Option<(&'r str, &'r ast::Decl)>,
    top_file: impl Fn(&str, &ast::Decl) -> Option<FileId>,
) -> (&'r str, &'r ast::Decl) {
    let mut seen: Vec<&ast::Decl> = Vec::new();
    loop {
        let (pkg, decl) = at;
        let DeclValue::Alias(alias) = &decl.value else {
            return at;
        };
        let (TypeKind::Named(name), true) = (&alias.ty.kind, alias.type_params.is_empty()) else {
            return at;
        };
        if seen.iter().any(|done| std::ptr::eq(*done, decl)) {
            return at;
        }
        seen.push(decl);
        file = top_file(pkg, decl).unwrap_or(file);
        match named(file, name) {
            Some(next) => at = next,
            None => return at,
        }
    }
}

/// The struct a literal named by `at`, of a package and found from `file`, builds (§5.8,
/// §5.12): `at` when it is one, else the struct at the end of the aliases it leads through,
/// each one whose type is a name, with types in brackets or none, `Job :: Check`, `Ints ::
/// Box[int]`, `Slot[T] :: Box[T]` or `Odd[T] :: Job`, each name read in its alias's own file.
/// `None` for anything else, and for an alias in a cycle, which is reported apart. `named`
/// and `top_file` are [`alias_end`]'s.
fn literal_end<'r>(
    mut at: (&'r str, &'r ast::Decl),
    mut file: FileId,
    named: impl Fn(FileId, &QName) -> Option<(&'r str, &'r ast::Decl)>,
    top_file: impl Fn(&str, &ast::Decl) -> Option<FileId>,
) -> Option<(&'r str, &'r ast::Decl)> {
    let mut seen: Vec<&ast::Decl> = Vec::new();
    loop {
        let (pkg, decl) = at;
        let alias = match &decl.value {
            DeclValue::Struct(_) => return Some(at),
            DeclValue::Alias(alias) => alias,
            _ => return None,
        };
        let name = match &alias.ty.kind {
            TypeKind::Named(name) => name,
            TypeKind::Applied { name, .. } => &**name,
            _ => return None,
        };
        if seen.iter().any(|done| std::ptr::eq(*done, decl)) {
            return None;
        }
        seen.push(decl);
        file = top_file(pkg, decl).unwrap_or(file);
        at = named(file, name)?;
    }
}

/// Pushes every name type `ty` holds onto `names`, in the order written.
pub(crate) fn named_in<'t>(ty: &'t ast::Type, names: &mut Vec<&'t QName>) {
    match &ty.kind {
        TypeKind::List(item) | TypeKind::Map(item) | TypeKind::Optional(item) => {
            named_in(item, names);
        }
        TypeKind::Result(value, error) => {
            named_in(value, names);
            named_in(error, names);
        }
        TypeKind::Named(name) => names.push(name),
        TypeKind::Applied { name, args } => {
            names.push(name);
            for arg in args {
                named_in(arg, names);
            }
        }
        TypeKind::Proc(sig) => {
            let params = sig.params.iter().filter_map(|p| p.ty.as_ref());
            for ty in params.chain(&sig.rets) {
                named_in(ty, names);
            }
        }
        TypeKind::Int
        | TypeKind::Float
        | TypeKind::Bool
        | TypeKind::String
        | TypeKind::Duration
        | TypeKind::Never
        | TypeKind::Nil
        | TypeKind::Error => {}
    }
}
