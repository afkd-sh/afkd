//! Type aliases (reference §2.14): what an alias of a struct, enum or schema stands for where
//! a type name is looked up, and the check that no alias reaches itself.

use std::collections::{HashMap, HashSet};

use super::{body_header, BodyHeader, Resolved, Resolver, Target};
use crate::ast::{self, DeclValue, QName, TypeKind};
use crate::consts::{Given, ALIAS_DEPTH};
use crate::diag::Diagnostic;
use crate::package::{FileId, Program};

/// One top-level alias's end (§5.12): the alias itself, to tell it from another declaration
/// at its key, and the declaration it stands for, with its package.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AliasEnd<'p> {
    pub(crate) alias: &'p ast::Decl,
    pub(crate) end: (&'p str, &'p ast::Decl),
}

/// Each top-level alias's end, by its file and its name's start.
pub(crate) type AliasEnds<'p> = HashMap<(FileId, usize), AliasEnd<'p>>;

/// What [`alias_path`] walked: the declaration it ended at, each alias it went through with
/// its key and package, in order, and where on that path the cycle it met starts, if any.
struct AliasPath<'r> {
    end: (&'r str, &'r ast::Decl),
    path: Vec<((FileId, usize), &'r str, &'r ast::Decl)>,
    cycle_from: Option<usize>,
}

impl<'p> Resolver<'p, '_> {
    /// Indexes every package's top-level aliases once the tables are built: the end each one
    /// stands for, so a chain of aliases is walked once, not once per alias on it, and the
    /// aliases a cycle report can start at, which alone need
    /// [`alias_cycle`](Self::alias_cycle)'s search.
    pub(super) fn index_aliases(&mut self) {
        let mut ends = std::mem::take(&mut self.alias_ends);
        let mut nodes: HashMap<(FileId, usize), usize> = HashMap::new();
        let mut aliases = Vec::new();
        for (&pkg, table) in &self.tables {
            for top in table.values() {
                let DeclValue::Alias(alias) = &top.decl.value else {
                    continue;
                };
                let key = (top.file, top.decl.name.span.start);
                nodes.insert(key, aliases.len());
                aliases.push((key, alias));
                if ends.contains_key(&key) {
                    continue;
                }
                let walk = alias_path(
                    (pkg, top.decl),
                    top.file,
                    &ends,
                    |file, name| self.decl_written(file, name),
                    |pkg, decl| self.top_file(pkg, decl),
                );
                for (i, (key, pkg, alias)) in walk.path.into_iter().enumerate() {
                    // A member of the cycle the walk met is itself (§5.12).
                    let end = match walk.cycle_from {
                        Some(from) if i >= from => (pkg, alias),
                        _ => walk.end,
                    };
                    ends.insert(key, AliasEnd { alias, end });
                }
            }
        }
        self.alias_ends = ends;
        // Follow the edges `reaches` follows, without its cut at earlier aliases.
        let edges: Vec<Vec<usize>> = aliases
            .iter()
            .map(|&((file, _), alias)| {
                names_of(&alias.ty)
                    .into_iter()
                    .filter_map(|name| {
                        let (pkg, next) = self.decl_written(file, name)?;
                        let key = (self.top_file(pkg, next)?, next.name.span.start);
                        nodes.get(&key).copied()
                    })
                    .collect()
            })
            .collect();
        let cycle = on_cycles(&edges);
        // A report starts at an alias only where the search back to it can end: at itself, or
        // at an alias of its cycle declared after it, since `reaches` stops at any earlier one.
        self.alias_cycle_starts = edges
            .iter()
            .enumerate()
            .flat_map(|(from, to)| to.iter().map(move |&to| (from, to)))
            .filter(|&(from, to)| {
                cycle[to].is_some() && cycle[from] == cycle[to] && aliases[from].0 >= aliases[to].0
            })
            .map(|(_, to)| aliases[to].0)
            .collect();
    }

    /// [`literal_end`] of `decl` of `pkg`, found from `file`, written with the types `types`
    /// in its brackets, in `file`.
    pub(crate) fn literal_end(
        &self,
        file: FileId,
        pkg: &'p str,
        decl: &'p ast::Decl,
        types: &'p [ast::Type],
    ) -> Option<(&'p str, &'p ast::Decl)> {
        literal_end(
            (pkg, decl),
            file,
            types,
            |file, name| self.decl_written(file, name),
            |pkg, decl| self.top_file(pkg, decl),
        )
    }

    /// The declaration `decl` of `pkg`, found from `file`, stands for, as [`alias_path`]
    /// walks to it. Inside a block a top-level alias's name may read a local definition, so
    /// the indexed ends are read only outside one.
    pub(crate) fn alias_end(
        &self,
        file: FileId,
        pkg: &'p str,
        decl: &'p ast::Decl,
    ) -> (&'p str, &'p ast::Decl) {
        let none = AliasEnds::new();
        let known = if self.scope.is_none() {
            &self.alias_ends
        } else {
            &none
        };
        alias_path(
            (pkg, decl),
            file,
            known,
            |file, name| self.decl_written(file, name),
            |pkg, decl| self.top_file(pkg, decl),
        )
        .end
    }

    /// `decl` of `pkg`, found from `file`, or the enum it names when it is an alias of one:
    /// what a member read off it reads, `Mood.Yes` as `Verdict.Yes`. An alias with type
    /// parameters whose type is a bare name that is not one of them is followed too,
    /// `Moody.Yes` as `Mood.Yes` for `Moody[T] :: Mood`.
    pub(crate) fn enum_of(
        &self,
        file: FileId,
        pkg: &'p str,
        decl: &'p ast::Decl,
    ) -> (&'p str, &'p ast::Decl) {
        let none = AliasEnds::new();
        let known = if self.scope.is_none() {
            &self.alias_ends
        } else {
            &none
        };
        enum_end(
            (pkg, decl),
            file,
            known,
            |file, name| self.decl_written(file, name),
            |pkg, decl| self.top_file(pkg, decl),
        )
        .unwrap_or((pkg, decl))
    }

    /// The plugin type `<leaf>.<Name>` that `decl` of `pkg`, found from `file`, is an alias
    /// of through any aliases, with the file that writes it (§5.12, §16.3): what an alias of
    /// a plugin's struct or enum builds or names.
    pub(crate) fn plugin_alias(
        &self,
        file: FileId,
        pkg: &'p str,
        decl: &'p ast::Decl,
    ) -> Option<(FileId, &'p QName)> {
        plugin_type_written(self.alias_end(file, pkg, decl), file, |pkg, decl| {
            self.top_file(pkg, decl)
        })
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
        // A top-level alias that neither it nor a later alias of its cycle names starts no
        // report: the search back to it would pass an earlier alias.
        let indexed = self.scope.is_none() && self.top_file(pkg, decl) == Some(file);
        if indexed && !self.alias_cycle_starts.contains(&start) {
            return;
        }
        let mut chain = vec![decl];
        if !self.reaches(decl, start, (file, pkg), &alias.ty, &mut chain) {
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
    /// The search keeps its own stack, one frame per alias it is inside, each with the names
    /// that alias's type holds and how many of them it has read.
    fn reaches(
        &self,
        start: &'p ast::Decl,
        from: (FileId, usize),
        at: (FileId, &'p str),
        ty: &'p ast::Type,
        chain: &mut Vec<&'p ast::Decl>,
    ) -> bool {
        let mut seen: HashSet<*const ast::Decl> = HashSet::new();
        let mut frames = vec![(names_of(ty), 0, at)];
        while let Some((names, read, at)) = frames.last_mut() {
            let at = *at;
            let Some(&name) = names.get(*read) else {
                frames.pop();
                // The root frame is `ty` itself, which pushed nothing.
                if !frames.is_empty() {
                    chain.pop();
                }
                continue;
            };
            *read += 1;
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
            if earlier || !seen.insert(next) {
                continue;
            }
            chain.push(next);
            frames.push((names_of(&alias.ty), 0, (file, pkg)));
        }
        false
    }
}

impl Resolved<'_> {
    /// [`Resolver::alias_end`] read off the finished tables, found from `file` of `program`.
    /// A top-level alias's name reads no local definition, so the indexed ends hold here.
    pub(crate) fn alias_end<'r>(
        &'r self,
        program: &'r Program,
        file: FileId,
        pkg: &'r str,
        decl: &'r ast::Decl,
    ) -> (&'r str, &'r ast::Decl) {
        alias_path(
            (pkg, decl),
            file,
            &self.alias_ends,
            |file, name| self.decl_written(program, file, name),
            |pkg, decl| self.top_file(pkg, decl),
        )
        .end
    }

    /// The file top-level declaration `decl` of `pkg` is declared in, read off the finished
    /// tables; `None` for a local one.
    fn top_file(&self, pkg: &str, decl: &ast::Decl) -> Option<FileId> {
        let declared = self.packages.get(pkg)?.names.get(&decl.name.name)?;
        std::ptr::eq(declared.decl, decl).then_some(declared.file)
    }

    /// [`Resolver::struct_body`] read off the finished tables, found from `file` of
    /// `program`.
    pub(crate) fn struct_body(
        &self,
        program: &Program,
        file: FileId,
        body: &ast::StructBody,
    ) -> BodyHeader {
        header_read(
            file,
            &body.header,
            &self.alias_ends,
            |file, name| self.decl_written(program, file, name),
            |pkg, decl| self.top_file(pkg, decl),
        )
    }

    /// [`Resolver::plugin_alias`] read off the finished tables.
    pub(crate) fn plugin_alias<'r>(
        &'r self,
        program: &'r Program,
        file: FileId,
        pkg: &'r str,
        decl: &'r ast::Decl,
    ) -> Option<(FileId, &'r QName)> {
        let end = self.alias_end(program, file, pkg, decl);
        plugin_type_written(end, file, |pkg, decl| self.top_file(pkg, decl))
    }

    /// [`Resolver::enum_of`] read off the finished tables: an alias with type parameters is
    /// followed too.
    pub(crate) fn enum_of<'r>(
        &'r self,
        program: &'r Program,
        file: FileId,
        pkg: &'r str,
        decl: &'r ast::Decl,
    ) -> (&'r str, &'r ast::Decl) {
        enum_end(
            (pkg, decl),
            file,
            &self.alias_ends,
            |file, name| self.decl_written(program, file, name),
            |pkg, decl| self.top_file(pkg, decl),
        )
        .unwrap_or((pkg, decl))
    }
}

/// The declaration `at`, of a package and found from `file`, stands for: an alias whose type
/// is another declaration's bare name, `Job :: Check` or `Step :: shared.Step`, is followed to
/// the first that is not such an alias, each name read in its alias's own file. Anything else,
/// an alias that takes type parameters, which is a type of its own whatever it names (§5.12),
/// and an alias in a cycle, which is reported apart, is itself. `named` reads a name in a file,
/// an alias as it is, and `top_file` the file a top-level declaration is in; a local one is in
/// the file it was found from. A top-level alias `known` holds ends the walk at its end: the
/// walk that indexed it went on from there just as this one would.
fn alias_path<'r>(
    mut at: (&'r str, &'r ast::Decl),
    mut file: FileId,
    known: &AliasEnds<'r>,
    named: impl Fn(FileId, &QName) -> Option<(&'r str, &'r ast::Decl)>,
    top_file: impl Fn(&str, &ast::Decl) -> Option<FileId>,
) -> AliasPath<'r> {
    let mut path = Vec::new();
    let mut seen: HashMap<*const ast::Decl, usize> = HashMap::new();
    let (end, cycle_from) = loop {
        let (pkg, decl) = at;
        let here = top_file(pkg, decl).unwrap_or(file);
        let key = (here, decl.name.span.start);
        if let Some(indexed) = known.get(&key).filter(|k| std::ptr::eq(k.alias, decl)) {
            break (indexed.end, None);
        }
        let DeclValue::Alias(alias) = &decl.value else {
            break (at, None);
        };
        let (TypeKind::Named(name), true) = (&alias.ty.kind, alias.type_params.is_empty()) else {
            break (at, None);
        };
        if let Some(&from) = seen.get(&std::ptr::from_ref(decl)) {
            break (at, Some(from));
        }
        seen.insert(decl, path.len());
        path.push((key, pkg, decl));
        file = here;
        match named(file, name) {
            Some(next) => at = next,
            None => break (at, None),
        }
    };
    AliasPath {
        end,
        path,
        cycle_from,
    }
}

/// The enum `at`, of a package and found from `file`, names the members of: the end of the
/// aliases it leads through by [`alias_path`] when that is an enum, and when it is an alias
/// that takes type parameters whose type is a bare name that is not one of them, `Moody[T] ::
/// Mood`, the enum that name leads to the same way, each name read in its alias's own file.
/// `None` for anything else, and for an alias in a cycle, which is reported apart. `known`,
/// `named` and `top_file` are [`alias_path`]'s.
fn enum_end<'r>(
    mut at: (&'r str, &'r ast::Decl),
    mut file: FileId,
    known: &AliasEnds<'r>,
    named: impl Fn(FileId, &QName) -> Option<(&'r str, &'r ast::Decl)>,
    top_file: impl Fn(&str, &ast::Decl) -> Option<FileId>,
) -> Option<(&'r str, &'r ast::Decl)> {
    let mut seen: HashSet<*const ast::Decl> = HashSet::new();
    loop {
        let end = alias_path(at, file, known, &named, &top_file).end;
        let (pkg, decl) = end;
        let DeclValue::Alias(alias) = &decl.value else {
            return matches!(decl.value, DeclValue::Enum(_)).then_some(end);
        };
        let TypeKind::Named(name) = &alias.ty.kind else {
            return None;
        };
        let own = match name.segments.as_slice() {
            [word] => alias
                .type_params
                .iter()
                .any(|param| param.name == word.name),
            _ => false,
        };
        if alias.type_params.is_empty() || own || !seen.insert(decl) {
            return None;
        }
        file = top_file(pkg, decl).unwrap_or(file);
        at = named(file, name)?;
    }
}

/// What the header `name` of a settings body written in `file` names (§5.3), read as
/// `Resolver::header_of` reads it: the declaration `named` finds for it, the end
/// of the aliases it leads through by [`alias_path`], the struct a literal of that builds by
/// [`literal_end`], and what [`body_header`] makes of the two. `known`, `named` and `top_file`
/// are [`alias_path`]'s: a finished load passes the alias ends it indexed, so a chain is walked
/// once, not once per body, and a reader with no index passes an empty one. A name `named`
/// finds no declaration for names no struct.
pub(crate) fn header_read<'r>(
    file: FileId,
    name: &QName,
    known: &AliasEnds<'r>,
    named: impl Fn(FileId, &QName) -> Option<(&'r str, &'r ast::Decl)>,
    top_file: impl Fn(&str, &ast::Decl) -> Option<FileId>,
) -> BodyHeader {
    let Some(written) = named(file, name) else {
        return BodyHeader::NotStruct;
    };
    let end = alias_path(written, file, known, &named, &top_file).end;
    let builds = literal_end(end, file, &[], &named, &top_file).is_some();
    body_header(end.1, builds)
}

/// The plugin type `<leaf>.<Name>` that `end`, the declaration an alias chain found from
/// `file` ends at, is an alias of, with the file that writes it: a chain that reaches a
/// plugin's struct or enum ends at its last alias, whose type no declaration answers (§5.12,
/// §16.3). `top_file` is [`alias_path`]'s; a local alias is in the file it was found from.
fn plugin_type_written<'r>(
    end: (&'r str, &'r ast::Decl),
    file: FileId,
    top_file: impl Fn(&str, &ast::Decl) -> Option<FileId>,
) -> Option<(FileId, &'r QName)> {
    let DeclValue::Alias(alias) = &end.1.value else {
        return None;
    };
    let TypeKind::Named(name) = &alias.ty.kind else {
        return None;
    };
    let plugin_type = alias.type_params.is_empty() && name.segments.len() == 2;
    plugin_type.then(|| (top_file(end.0, end.1).unwrap_or(file), name))
}

/// The struct a literal named by `at`, of a package and found from `file`, builds (§5.8,
/// §5.12): `at` when it is one, else the struct at the end of the aliases it leads through,
/// each one whose type is a name, with types in brackets or none, `Job :: Check`, `Ints ::
/// Box[int]`, `Slot[T] :: Box[T]` or `Odd[T] :: Job`, each name read in its alias's own file.
/// An alias's type parameters are read as the types written for them, as [`Given`] holds
/// them: `written`, the types in the literal's brackets, written in `file`, then each
/// alias's own, so `Id[T] :: T` written `Id[Job]{ … }` ends at `Job`, and so does the chain
/// `Id2[T] :: Id[T]`. `None` for anything else, and for an alias in a cycle, which is
/// reported apart: one that gives no types is seen twice, one that gives types is cut after
/// [`ALIAS_DEPTH`] steps, as `Id[Id[Job]]` is no cycle. `named` and `top_file` are
/// [`alias_path`]'s.
fn literal_end<'r>(
    mut at: (&'r str, &'r ast::Decl),
    mut file: FileId,
    written: &'r [ast::Type],
    named: impl Fn(FileId, &QName) -> Option<(&'r str, &'r ast::Decl)>,
    top_file: impl Fn(&str, &ast::Decl) -> Option<FileId>,
) -> Option<(&'r str, &'r ast::Decl)> {
    let mut seen: HashSet<*const ast::Decl> = HashSet::new();
    let mut steps = 0;
    // The types given to the alias `at`, written in `file`, and what is given where they are.
    let mut args = written;
    let mut given = Given::default();
    loop {
        let (pkg, decl) = at;
        let alias = match &decl.value {
            DeclValue::Struct(_) => return Some(at),
            DeclValue::Alias(alias) => alias,
            _ => return None,
        };
        if args.is_empty() {
            if !seen.insert(decl) {
                return None;
            }
        } else {
            steps += 1;
            if steps > ALIAS_DEPTH {
                return None;
            }
        }
        let mut inner = given.taken(&alias.type_params, args, file);
        let mut ty = &alias.ty;
        let mut ty_file = top_file(pkg, decl).unwrap_or(file);
        while let Some((given_file, given_ty, outer)) = inner.get(ty) {
            (ty, ty_file, inner) = (given_ty, given_file, outer);
        }
        (args, at) = match &ty.kind {
            TypeKind::Named(name) => (&[][..], named(ty_file, name)?),
            TypeKind::Applied { name, args } => (args.as_slice(), named(ty_file, name)?),
            _ => return None,
        };
        file = ty_file;
        given = inner;
    }
}

/// Each node of graph `edges`, each node's edges by index, numbered by the strongly connected
/// component it is in when it lies on a cycle: when the component has more than one node, or
/// it is one node with an edge to itself; `None` otherwise. Tarjan's search, with a stack of
/// its own: one frame per node it is inside, with how many of that node's edges it has
/// followed.
fn on_cycles(edges: &[Vec<usize>]) -> Vec<Option<usize>> {
    let mut order: Vec<Option<usize>> = vec![None; edges.len()];
    let mut low = vec![0; edges.len()];
    let mut open = vec![false; edges.len()];
    let mut stack = Vec::new();
    let mut cycle = vec![None; edges.len()];
    let mut components = 0;
    let mut next = 0;
    for root in 0..edges.len() {
        if order[root].is_some() {
            continue;
        }
        order[root] = Some(next);
        low[root] = next;
        next += 1;
        stack.push(root);
        open[root] = true;
        let mut frames = vec![(root, 0)];
        while let Some((node, followed)) = frames.last_mut() {
            let node = *node;
            if let Some(&to) = edges[node].get(*followed) {
                *followed += 1;
                match order[to] {
                    None => {
                        order[to] = Some(next);
                        low[to] = next;
                        next += 1;
                        stack.push(to);
                        open[to] = true;
                        frames.push((to, 0));
                    }
                    Some(at) if open[to] => low[node] = low[node].min(at),
                    Some(_) => {}
                }
                continue;
            }
            frames.pop();
            if let Some(&(parent, _)) = frames.last() {
                low[parent] = low[parent].min(low[node]);
            }
            if order[node] != Some(low[node]) {
                continue;
            }
            let mut component = Vec::new();
            while let Some(member) = stack.pop() {
                open[member] = false;
                component.push(member);
                if member == node {
                    break;
                }
            }
            if component.len() > 1 || edges[node].contains(&node) {
                for member in component {
                    cycle[member] = Some(components);
                }
                components += 1;
            }
        }
    }
    cycle
}

/// The names type `ty` holds, in the order written.
fn names_of(ty: &ast::Type) -> Vec<&QName> {
    let mut names = Vec::new();
    named_in(ty, &mut names);
    names
}

/// Pushes every name type `ty` holds onto `names`, in the order written.
pub(crate) fn named_in<'t>(ty: &'t ast::Type, names: &mut Vec<&'t QName>) {
    match &ty.kind {
        TypeKind::List(item) | TypeKind::Optional(item) => named_in(item, names),
        TypeKind::Map(one, other) | TypeKind::Result(one, other) => {
            named_in(one, names);
            named_in(other, names);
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
        | TypeKind::Discard
        | TypeKind::Error => {}
    }
}
