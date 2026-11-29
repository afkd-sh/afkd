//! The `unused-declaration` and `unused-import` rules (§16.4): what the load's resolver
//! recorded as named, turned into findings. A top-level constant, proc, struct, enum, type
//! alias, jail or queue that no other place names is dead code, and an import whose binding
//! nothing in its file names does nothing. An import's finding is the checker's too, like
//! `unused-value`'s ([`unused_import_findings`]); a declaration's is lint's alone
//! ([`unused_declaration_findings`]), so a conformance case or a doc fence that declares
//! something to show it is not warned of.

use std::collections::{BTreeMap, BTreeSet};

use crate::ast::{DeclValue, DefKind, Item};
use crate::diag::{Diagnostic, Lint, Span};
use crate::package::{leaf, settle, FileDiagnostic, FileId, PackageOrigin, PluginShape, Program};
use crate::resolve::Resolved;

/// The `unused-declaration` and `unused-import` findings of `program`, resolved as
/// `resolved`, ordered by file and where each starts: both seams below, settled.
///
/// A service, a `main` proc, the `daemon` block and an agent are never findings, and neither
/// is anything a conf pack's package declares, which a plugin's
/// user cannot edit. A package import, or a conf pack's, is not a finding when the package, or
/// one its imports reach, declares a service: importing loads its services whether or not
/// any name is used (§12.4).
#[must_use]
pub fn unused_findings<'p>(program: &'p Program, resolved: &Resolved<'p>) -> Vec<FileDiagnostic> {
    let mut found = unused_declaration_findings(program, resolved);
    found.extend(unused_import_findings(program, resolved));
    settle(&mut found);
    found
}

/// Whether `package` is a conf pack's.
fn is_conf_pack(program: &Program, package: &str) -> bool {
    program
        .packages
        .get(package)
        .is_some_and(|p| matches!(p.origin, PackageOrigin::ConfPack { .. }))
}

/// The `unused-declaration` findings alone: one per candidate no name reached. Only
/// `afkd lint` reads them.
#[must_use]
pub fn unused_declaration_findings<'p>(
    program: &'p Program,
    resolved: &Resolved<'p>,
) -> Vec<FileDiagnostic> {
    let mut found = Vec::new();
    for pkg in program.packages.keys() {
        let Some(names) = resolved.packages.get(pkg) else {
            continue;
        };
        if is_conf_pack(program, pkg) {
            continue;
        }
        for declared in names.names.values() {
            let decl = declared.decl;
            let name = decl.name.name.as_str();
            let candidate = match &decl.value {
                DeclValue::Const(_)
                | DeclValue::Proc(_)
                | DeclValue::Struct(_)
                | DeclValue::Enum(_)
                | DeclValue::Alias(_)
                // A struct constant, `NAME :: Team { … }`.
                | DeclValue::StructBody(_) => true,
                DeclValue::Def(def) => matches!(def.kind, DefKind::Sandbox | DefKind::Queue),
            };
            if !candidate || resolved.named.contains(&(pkg.as_str(), name)) {
                continue;
            }
            found.push(FileDiagnostic {
                file: declared.file,
                diagnostic: Diagnostic::warning(
                    Lint::UnusedDeclaration,
                    decl.name.span,
                    format!("{name} is declared but never used"),
                )
                .hint("remove it, or name it where it is meant to be used"),
            });
        }
    }
    found
}

/// The `unused-import` findings alone: one per import of a file whose binding no name of the
/// file reached, but for one that loads services. Each names the binding, the `as` name when
/// the import has one, at the import's path, and its hint quotes the import line. The checker
/// reports them with its own diagnostics, as it does `unused-value`.
#[must_use]
pub fn unused_import_findings<'p>(
    program: &'p Program,
    resolved: &Resolved<'p>,
) -> Vec<FileDiagnostic> {
    let serving = packages_reaching_a_service(program, resolved);
    let mut found = Vec::new();
    let mut push = |file: FileId, import: Span, path: Span, bound: &str| {
        let text = program.source(file).text();
        let line = text.get(import.start..import.end).unwrap_or_default();
        found.push(FileDiagnostic {
            file,
            diagnostic: Diagnostic::warning(
                Lint::UnusedImport,
                path,
                format!("{bound} is imported but never used"),
            )
            .hint(format!("remove the line {line}")),
        });
    };
    for package in program.packages.values() {
        if matches!(package.origin, PackageOrigin::ConfPack { .. }) {
            continue;
        }
        for file in &package.files {
            let Some(scope) = resolved.files.get(&file.id) else {
                continue;
            };
            let named = |bound: &str| {
                resolved
                    .imports_named
                    .contains(&(file.id, bound.to_owned()))
            };
            for import in &file.imports.packages {
                let bound = import
                    .alias
                    .as_ref()
                    .map_or(import.name.as_str(), |alias| alias.name.as_str());
                let held = scope.packages.get(bound).map(String::as_str) == Some(&*import.name);
                if held && !named(bound) && !serving.contains(import.name.as_str()) {
                    push(file.id, import.span, import.path_span, bound);
                }
            }
            for import in &file.imports.plugins {
                let bound = import
                    .alias
                    .as_ref()
                    .map_or(leaf(&import.name), |alias| alias.name.as_str());
                let held = scope
                    .plugins
                    .get(bound)
                    .is_some_and(|p| p.install == import.name);
                let serves = conf_pack_package(program, &import.name)
                    .is_some_and(|pkg| serving.contains(pkg));
                if held && !named(bound) && !serves {
                    push(file.id, import.span, import.path_span, bound);
                }
            }
            for import in &file.imports.std {
                let Some(package) = import.package else {
                    continue;
                };
                let bound = import
                    .alias
                    .as_ref()
                    .map_or(package.binds(), |alias| alias.name.as_str());
                let held = scope
                    .std
                    .bound(bound)
                    .is_some_and(|p| p.path() == package.path());
                if held && !named(bound) {
                    push(file.id, import.span, import.path_span, bound);
                }
            }
        }
    }
    found
}

/// The name of the package the conf pack installed as `install` loaded as.
fn conf_pack_package<'p>(program: &'p Program, install: &str) -> Option<&'p str> {
    program
        .packages
        .iter()
        .find(|(_, p)| matches!(&p.origin, PackageOrigin::ConfPack { plugin } if plugin == install))
        .map(|(name, _)| name.as_str())
}

/// The packages that declare a service, or whose imports reach one that does, through
/// packages and conf packs.
fn packages_reaching_a_service<'p>(
    program: &'p Program,
    resolved: &Resolved<'p>,
) -> BTreeSet<&'p str> {
    let mut reaching: BTreeSet<&str> = BTreeSet::new();
    let mut imports: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (name, package) in &program.packages {
        let name = name.as_str();
        let declares = package.files.iter().any(|file| {
            file.ast.items.iter().any(|item| {
                matches!(item, Item::Decl(decl)
                    if matches!(&decl.value, DeclValue::Def(def) if def.kind == DefKind::Service))
            })
        });
        if declares {
            reaching.insert(name);
        }
        let edges = imports.entry(name).or_default();
        for file in &package.files {
            let Some(scope) = resolved.files.get(&file.id) else {
                continue;
            };
            edges.extend(scope.packages.values().map(String::as_str));
            for plugin in scope.plugins.values() {
                if plugin.shape == Some(PluginShape::ConfPack) {
                    edges.extend(conf_pack_package(program, &plugin.install));
                }
            }
        }
    }
    // Each round adds the packages that import one already in; a package is added once.
    loop {
        let before = reaching.len();
        for (name, edges) in &imports {
            if edges.iter().any(|edge| reaching.contains(edge)) {
                reaching.insert(name);
            }
        }
        if reaching.len() == before {
            return reaching;
        }
    }
}
