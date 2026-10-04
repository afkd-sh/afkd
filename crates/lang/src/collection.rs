//! The core collection (lang-v2 §3.4, §14): the std packages afkd ships, which a file
//! imports by path as it imports a config package or a plugin, `import "core"` and
//! `import "core:fs"`. Beyond the keywords and the prelude nothing is ambient, and no
//! std name is reserved.
//!
//! [`PACKAGES`] is the collection. Each package binds one name in the file that imports
//! it, its default or the import's `as` name, except `core:schedule`, whose five kinds
//! are written bare. A file's [`StdBindings`] are the std imports it made. The resolver
//! and the checker read every std name through the same three lookups here, a value's
//! namespace ([`StdBindings::value_target`]), a service kind
//! ([`StdBindings::service_kind`]) and a named type ([`StdBindings::std_type`]), so the
//! two cannot disagree.
//!
//! **Staging.** While configs move to the imports, a std name a file uses without its
//! import still resolves as it did when it was ambient, and the lookup says so with a
//! [`Staged`], which the resolver reports as one warning per missing import
//! ([`staging_warning`]). The old spellings resolve the same way: `afkd.Run` is
//! `core.Run`, the bare `Process_Result` is `core.Process_Result` and
//! `afkd.Webhook_Request` is `webhook.Request`. A name the file imports under another
//! name has no fallback: `import "core:fs" as std_fs` leaves `fs` unknown.

use std::collections::{BTreeMap, BTreeSet};

use crate::diag::{Diagnostic, LabelKind, Severity, Span};
use crate::suggest::nearest;
use crate::types::{ErrorOf, Type};

/// The collection a std import path names: `core`, or `core:<package>`.
pub const COLLECTION: &str = "core";

/// One std package.
#[derive(Debug, PartialEq, Eq)]
pub struct StdPackage {
    /// Its import path: `core`, `core:fs`.
    pub path: &'static str,
    /// The name its import binds when it has no `as`; `None` for `core:schedule`, whose
    /// kinds are written bare.
    pub binds: Option<&'static str>,
    /// The service kinds it provides (§13).
    pub kinds: &'static [&'static str],
    /// The types it declares, written `<name>.<Type>`.
    pub types: &'static [&'static str],
    /// Whether code reads functions or values off its name (§14): a namespace that was
    /// ambient before the collection, and so has a staged fallback in code.
    namespace: bool,
}

/// The core collection, `core` first.
pub const PACKAGES: [StdPackage; 8] = [
    StdPackage {
        path: "core",
        binds: Some("core"),
        kinds: &[],
        types: &crate::types::CORE_TYPES,
        namespace: false,
    },
    StdPackage {
        path: "core:fs",
        binds: Some("fs"),
        kinds: &[],
        types: &["Error"],
        namespace: true,
    },
    StdPackage {
        path: "core:git",
        binds: Some("git"),
        kinds: &[],
        types: &["Error"],
        namespace: true,
    },
    StdPackage {
        path: "core:env",
        binds: Some("env"),
        kinds: &[],
        types: &[],
        namespace: true,
    },
    StdPackage {
        path: "core:daemon",
        binds: Some("daemon"),
        kinds: &[],
        types: &["Error"],
        namespace: true,
    },
    StdPackage {
        path: "core:schedule",
        binds: None,
        kinds: &["interval", "daily", "hourly", "monthly", "manual"],
        types: &[],
        namespace: false,
    },
    StdPackage {
        path: "core:fswatch",
        binds: Some("fswatch"),
        kinds: &["fswatch"],
        types: &[],
        namespace: false,
    },
    StdPackage {
        path: "core:webhook",
        binds: Some("webhook"),
        kinds: &["webhook"],
        types: &["Request"],
        namespace: false,
    },
];

/// The std package at import path `path`.
pub fn package(path: &str) -> Option<&'static StdPackage> {
    PACKAGES.iter().find(|p| p.path == path)
}

/// The std package at `path`, which the collection is known to have.
fn known(path: &str) -> &'static StdPackage {
    package(path).unwrap_or_else(|| panic!("the collection has {path}"))
}

/// The std package whose import binds `name` by default.
fn by_name(name: &str) -> Option<&'static StdPackage> {
    PACKAGES.iter().find(|p| p.binds == Some(name))
}

/// The std package that provides service kind `kind`.
fn of_kind(kind: &str) -> Option<&'static StdPackage> {
    PACKAGES.iter().find(|p| p.kinds.contains(&kind))
}

/// The names the std imports bind by default, in the collection's order: `core`, `fs`,
/// `git`, `env`, `daemon`, `fswatch`, `webhook`.
pub fn std_names() -> Vec<&'static str> {
    PACKAGES.iter().filter_map(|p| p.binds).collect()
}

/// Every std import path, in the collection's order.
pub fn paths() -> Vec<&'static str> {
    PACKAGES.iter().map(|p| p.path).collect()
}

/// Whether an import path names a std package rather than a config package: `core`,
/// or any path with a `:`, which a directory's never has.
pub(crate) fn is_std_path(path: &str) -> bool {
    path == COLLECTION || path.contains(':')
}

/// The std package import path `path` names, or the error at `span` saying why it names
/// none: an unknown collection, or no such package in `core`.
pub(crate) fn find(path: &str, span: Span) -> Result<&'static StdPackage, Diagnostic> {
    if let Some(package) = package(path) {
        return Ok(package);
    }
    let collection = path.split(':').next().unwrap_or(path);
    if collection != COLLECTION {
        return Err(
            Diagnostic::error(span, format!("unknown collection \"{collection}\"")).hint(format!(
                "std packages come from {COLLECTION}, as in import \"core:fs\""
            )),
        );
    }
    let all = paths();
    let diagnostic = Diagnostic::error(span, format!("unknown std package \"{path}\""));
    let diagnostic = match nearest(path, &all) {
        Some(near) => diagnostic.hint(format!("did you mean import \"{near}\"?")),
        None => diagnostic.hint("import one of the packages the note lists"),
    };
    Err(diagnostic.note(format!("the core packages are {}", all.join(", "))))
}

/// The name to suggest after `as` for a std package whose import binds `name`.
pub(crate) fn alias_for(name: &str) -> String {
    format!("std_{name}")
}

/// What a message calls the std package a value target `ns` names: a std namespace when
/// code reads values off it, else a std package.
pub(crate) fn noun(ns: &str) -> &'static str {
    match by_name(ns) {
        Some(package) if !package.namespace => "std package",
        _ => "std namespace",
    }
}

/// The error for the std package a value target `ns` names, which the file binds as
/// `name`, read as a value at `span`.
pub(crate) fn not_a_value(span: Span, ns: &str, name: &str) -> Diagnostic {
    let diagnostic = Diagnostic::error(span, format!("{} {name} is not a value", noun(ns)));
    match by_name(ns) {
        Some(package) if !package.namespace => diagnostic.hint(declares_only(package, name)),
        _ => diagnostic.hint(format!("name one of its members, as in {name}.<name>")),
    }
}

/// The error for `member`, read at `at` (the whole read at `whole`), off the std package
/// a value target `ns` names, which the file binds as `name`, when that package declares
/// no values; `None` for a namespace, whose members are its functions.
pub(crate) fn no_value(
    whole: Span,
    at: Span,
    ns: &str,
    name: &str,
    member: &str,
) -> Option<Diagnostic> {
    let package = by_name(ns).filter(|p| !p.namespace)?;
    Some(if package.types.contains(&member) {
        Diagnostic::error(whole, format!("{name}.{member} is a type, not a value")).hint(format!(
            "write it where a type goes, as in p: {name}.{member}"
        ))
    } else {
        Diagnostic::error(at, format!("std package {name} has no value \"{member}\""))
            .hint(declares_only(package, name))
    })
}

/// What `package`, which declares no values and which the file binds as `name`, declares
/// instead: `core declares only types, such as core.Run`.
fn declares_only(package: &StdPackage, name: &str) -> String {
    // A package with a name binds it to its one kind.
    let kinds = (!package.kinds.is_empty()).then(|| format!("service kind {name}"));
    let types = match package.types {
        [] => None,
        [only] => Some(format!("type {name}.{only}")),
        [first, ..] => Some(format!("types, such as {name}.{first}")),
    };
    let what: Vec<String> = kinds.into_iter().chain(types).collect();
    format!("{name} declares only {}", what.join(" and "))
}

/// The std imports of one file (§3.4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StdBindings {
    /// Each name a std import binds, with that package's path and the span of the name:
    /// the `as` name, or the path.
    bound: BTreeMap<String, (&'static str, Span)>,
    /// The path of every std package the file imports, whatever name it is under.
    imported: BTreeSet<&'static str>,
}

impl StdBindings {
    /// Records that the file imports `path`.
    pub(crate) fn import(&mut self, path: &'static str) {
        self.imported.insert(path);
    }

    /// Binds `name`, at `span`, to the std package at `path`.
    pub(crate) fn bind(&mut self, name: &str, path: &'static str, span: Span) {
        self.bound.insert(name.to_string(), (path, span));
    }

    /// Whether the file imports the std package at `path`, under any name.
    pub fn imports(&self, path: &str) -> bool {
        self.imported.contains(path)
    }

    /// The std package `name` is bound to in the file.
    pub fn bound(&self, name: &str) -> Option<&'static StdPackage> {
        self.bound.get(name).and_then(|(path, _)| package(path))
    }

    /// Where `name` is bound: its `as` name, or the import's path.
    pub(crate) fn span_of(&self, name: &str) -> Option<Span> {
        self.bound.get(name).map(|(_, span)| *span)
    }

    /// The names the file's std imports bind, in name order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.bound.keys().map(String::as_str)
    }

    /// The name the file uses for the std package at `path`: its bound name, else the
    /// package's default.
    fn name_of(&self, package: &'static StdPackage) -> &str {
        self.bound
            .iter()
            .find(|(_, (path, _))| *path == package.path)
            .map(|(name, _)| name.as_str())
            .or(package.binds)
            .unwrap_or(package.path)
    }

    /// The std namespace `name` names in the file, by its default name (`fs` for
    /// `std_fs`), after the file's own names, packages and plugins: a std import bound
    /// to it, or a namespace whose package the file does not import under any name,
    /// which is [`Staged`].
    pub(crate) fn value_target(&self, name: &str) -> Option<(&'static str, Option<Staged>)> {
        if let Some(package) = self.bound(name) {
            return package.binds.map(|ns| (ns, None));
        }
        let package = by_name(name).filter(|p| p.namespace && !self.imports(p.path))?;
        let staged = Staged::Import {
            path: package.path,
            what: name.to_string(),
        };
        package.binds.map(|ns| (ns, Some(staged)))
    }

    /// The names code may read a std namespace by in the file, for a did-you-mean: its
    /// bound ones, and the staged fallbacks.
    pub(crate) fn value_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.names().collect();
        for package in PACKAGES.iter().filter(|p| p.namespace) {
            match package.binds {
                Some(ns) if !self.imports(package.path) && !names.contains(&ns) => {
                    names.push(ns);
                }
                _ => {}
            }
        }
        names
    }

    /// The compiled-in service kind `service(name)` names in the file, by its canonical
    /// name, and how it is staged; `plugin` when the file imports a plugin as `name`,
    /// which wins over a kind of a std package the file does not import. A kind of
    /// `core:schedule` wins over the plugin when the file imports it.
    pub(crate) fn service_kind(
        &self,
        name: &str,
        plugin: bool,
    ) -> Option<(&'static str, Option<Staged>)> {
        match self.builtin_kind(name) {
            KindOf::Std(kind) => Some((kind, None)),
            KindOf::Staged(kind, staged) if !plugin => Some((kind, Some(staged))),
            KindOf::Staged(..) | KindOf::None => None,
        }
    }

    /// The import path and bound name of the std package providing service kind `kind`,
    /// when the file imports it under another name: `service(webhook)` beside
    /// `import "core:webhook" as hook`.
    pub(crate) fn renamed_kind(&self, kind: &str) -> Option<(&'static str, &str)> {
        let package = of_kind(kind).filter(|p| self.imports(p.path))?;
        let bound = self.name_of(package);
        (package.binds.is_some() && bound != kind).then_some((package.path, bound))
    }

    /// The import path and bound name of the std package whose import binds `name` by
    /// default, when the file imports it under another name: `fs` beside
    /// `import "core:fs" as std_fs`.
    pub(crate) fn imported_as(&self, name: &str) -> Option<(&'static str, &str)> {
        let package = by_name(name).filter(|p| self.imports(p.path))?;
        let bound = self.name_of(package);
        (bound != name).then_some((package.path, bound))
    }

    /// The name the file reads std namespace `ns` by: its bound name, else `ns`.
    pub(crate) fn namespace_name<'s>(&'s self, ns: &'s str) -> &'s str {
        by_name(ns).map_or(ns, |package| self.name_of(package))
    }

    /// What one-segment `service(name)` is among the std kinds of the file.
    fn builtin_kind(&self, name: &str) -> KindOf {
        let schedule = known("core:schedule");
        if self.imports(schedule.path) && schedule.kinds.contains(&name) {
            return KindOf::Std(kind_in(schedule, name));
        }
        if let Some(package) = self.bound(name) {
            return match package.kinds.first() {
                Some(kind) => KindOf::Std(kind),
                None => KindOf::None,
            };
        }
        match of_kind(name) {
            Some(package) if !self.imports(package.path) => KindOf::Staged(
                kind_in(package, name),
                Staged::Import {
                    path: package.path,
                    what: format!("service kind {name}"),
                },
            ),
            _ => KindOf::None,
        }
    }

    /// The std type `segments` name in the file, once they are known to name no struct,
    /// enum, package or plugin of the file's: a type of a std import bound to the first
    /// segment, of a std package the file does not import ([`Staged`]), or an old
    /// spelling ([`Staged`]); else the hint for an unknown one, or [`StdType::NotStd`].
    pub(crate) fn std_type(&self, segments: &[&str]) -> StdType {
        match segments {
            [name, ty] => {
                if let Some(package) = self.bound(name) {
                    return match type_of(package, ty) {
                        Some(found) => StdType::Found(found, None),
                        None => StdType::Unknown(types_hint(package, name, ty)),
                    };
                }
                if *name == "afkd" {
                    return self.afkd_type(ty);
                }
                match by_name(name).filter(|p| !self.imports(p.path)) {
                    Some(package) => match type_of(package, ty) {
                        Some(found) => {
                            let staged = Staged::Import {
                                path: package.path,
                                what: name.to_string(),
                            };
                            StdType::Found(found, Some(staged))
                        }
                        None => StdType::Unknown(types_hint(package, name, ty)),
                    },
                    None => StdType::NotStd,
                }
            }
            ["Process_Result"] => self.renamed("Process_Result", known("core"), "Process_Result"),
            _ => StdType::NotStd,
        }
    }

    /// `afkd.<ty>`, the old spelling of a `core` type or of `webhook.Request`.
    fn afkd_type(&self, ty: &str) -> StdType {
        let old = format!("afkd.{ty}");
        match ty {
            "Result" => StdType::Unknown(
                "a call that can fail returns its package's error, nil when it worked: \
                 fs.Error, git.Error, daemon.Error, or <plugin>.Error for a plugin's actions"
                    .to_string(),
            ),
            "Webhook_Request" => self.renamed(&old, known("core:webhook"), "Request"),
            _ if Type::core(ty).is_some() => self.renamed(&old, known("core"), ty),
            _ => StdType::Unknown(types_hint(known("core"), "core", ty)),
        }
    }

    /// `old`, now type `ty` of `package`.
    fn renamed(&self, old: &str, package: &'static StdPackage, ty: &str) -> StdType {
        let found = type_of(package, ty).expect("a renamed type is a type of its package");
        let staged = Staged::Renamed {
            old: old.to_string(),
            new: format!("{}.{ty}", self.name_of(package)),
            path: package.path,
            add_import: !self.imports(package.path),
        };
        StdType::Found(found, Some(staged))
    }
}

/// `name` as package `package` spells its kind: the same name, as a `'static` str.
fn kind_in(package: &'static StdPackage, name: &str) -> &'static str {
    package
        .kinds
        .iter()
        .find(|k| **k == name)
        .expect("the package provides the kind")
}

/// The checked type of `package`'s type `ty`.
fn type_of(package: &StdPackage, ty: &str) -> Option<Type> {
    if !package.types.contains(&ty) {
        return None;
    }
    match package.path {
        "core" => Type::core(ty),
        "core:webhook" => Some(Type::WebhookRequest),
        path => ErrorOf::std(path.trim_start_matches("core:")).map(Type::Error),
    }
}

/// The hint for `name.ty`, no type of `package`, which the file names `name`.
fn types_hint(package: &StdPackage, name: &str, ty: &str) -> String {
    match package.types {
        [] => format!("{} declares no types", package.path),
        [only] => format!("{name}'s only type is {name}.{only}"),
        types => match nearest(ty, types) {
            Some(near) => format!("did you mean \"{name}.{near}\"?"),
            None => {
                let all: Vec<String> = types.iter().map(|t| format!("{name}.{t}")).collect();
                format!("the {} types are {}", package.path, all.join(", "))
            }
        },
    }
}

/// What [`StdBindings::std_type`] makes of a named type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StdType {
    /// A std type, and how it is staged, if it is.
    Found(Type, Option<Staged>),
    /// Not a type of the std package it names; the hint says what is.
    Unknown(String),
    /// Not a std type's spelling.
    NotStd,
}

/// What a one-segment service kind is among the std kinds of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum KindOf {
    /// A kind of a std package the file imports; it wins over a plugin of that name.
    Std(&'static str),
    /// A kind of a std package the file does not import under any name: a plugin of
    /// that name wins over it.
    Staged(&'static str, Staged),
    /// No std kind.
    None,
}

/// A std name a file uses without its import, which loads with a warning while configs
/// move to the imports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Staged {
    /// A name of the std package at `path`, which the file does not import: `what` is
    /// how the warning names it, `fs` or `service kind daily`.
    Import { path: &'static str, what: String },
    /// An old spelling, `old`, of what the file writes `new`, from the std package at
    /// `path`; `add_import` when the file does not import it.
    Renamed {
        old: String,
        new: String,
        path: &'static str,
        add_import: bool,
    },
}

impl Staged {
    /// What one warning per file covers, so a file is told once of each.
    pub(crate) fn key(&self) -> StagedKey {
        match self {
            Staged::Import { path, .. } => StagedKey::Import(path),
            Staged::Renamed { old, .. } => StagedKey::Renamed(old.clone()),
        }
    }
}

/// What one staging warning per file covers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StagedKey {
    /// A missing import, by its path.
    Import(&'static str),
    /// An old spelling, by itself.
    Renamed(String),
}

/// What every staging warning notes, and [`needs_std_import`] looks for.
const STAGING_NOTE: &str =
    "a name from the core collection needs its import in each file that uses it";

/// The warning for `staged`, first used at `span`.
pub(crate) fn staging_warning(span: Span, staged: &Staged) -> Diagnostic {
    let diagnostic = match staged {
        Staged::Import { path, what } => {
            Diagnostic::warning(span, format!("{what} is not imported in this file"))
                .hint(format!("add import \"{path}\" at the top of the file"))
        }
        Staged::Renamed {
            old,
            new,
            path,
            add_import,
        } => {
            let hint = if *add_import {
                format!("write {new}, and add import \"{path}\" at the top of the file")
            } else {
                format!("write {new}")
            };
            Diagnostic::warning(span, format!("{old} is now {new}")).hint(hint)
        }
    };
    diagnostic.note(STAGING_NOTE)
}

/// Whether `diagnostic` is a staging warning: a std name used without its import, or an
/// old spelling of one. The repo's own files and examples must give none.
pub fn needs_std_import(diagnostic: &Diagnostic) -> bool {
    diagnostic.severity == Severity::Warning
        && diagnostic
            .labels
            .iter()
            .any(|l| l.kind == LabelKind::Note && l.message == STAGING_NOTE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::CORE_TYPES;

    fn bindings(imports: &[(&'static str, &str)]) -> StdBindings {
        let mut std = StdBindings::default();
        for (path, name) in imports {
            std.import(path);
            if !name.is_empty() {
                std.bind(name, path, Span::default());
            }
        }
        std
    }

    #[test]
    fn the_collection_is_the_cards_table() {
        assert_eq!(
            paths(),
            [
                "core",
                "core:fs",
                "core:git",
                "core:env",
                "core:daemon",
                "core:schedule",
                "core:fswatch",
                "core:webhook"
            ]
        );
        assert_eq!(
            std_names(),
            ["core", "fs", "git", "env", "daemon", "fswatch", "webhook"]
        );
        let kinds: Vec<&str> = PACKAGES
            .iter()
            .flat_map(|p| p.kinds.iter().copied())
            .collect();
        let mut compiled = crate::schema::TRIGGER_KINDS.to_vec();
        compiled.sort_unstable();
        let mut sorted = kinds.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted, compiled,
            "every compiled trigger kind has one package"
        );
        for package in &PACKAGES {
            for ty in package.types {
                assert!(type_of(package, ty).is_some(), "{}.{ty}", package.path);
            }
        }
        assert_eq!(PACKAGES[0].types, CORE_TYPES);
        assert_eq!(
            type_of(package("core:webhook").unwrap(), "Request").map(|t| t.to_string()),
            Some("webhook.Request".into())
        );
        assert_eq!(
            type_of(package("core:daemon").unwrap(), "Error").map(|t| t.to_string()),
            Some("daemon.Error".into())
        );
    }

    #[test]
    fn a_path_names_a_package_or_says_why_not() {
        assert!(is_std_path("core") && is_std_path("vendor:claude") && !is_std_path("lib/core"));
        assert_eq!(
            find("core:git", Span::default()).unwrap().binds,
            Some("git")
        );
        let near = find("core:gti", Span::default()).unwrap_err();
        assert_eq!(near.message, "unknown std package \"core:gti\"");
        assert_eq!(near.labels[0].message, "did you mean import \"core:git\"?");
        assert!(near.labels[1]
            .message
            .starts_with("the core packages are core, core:fs"));
        let vendor = find("vendor:claude", Span::default()).unwrap_err();
        assert_eq!(vendor.message, "unknown collection \"vendor\"");
    }

    #[test]
    fn names_resolve_through_their_import_or_are_staged() {
        let none = bindings(&[]);
        let (ns, staged) = none.value_target("fs").unwrap();
        assert_eq!(ns, "fs");
        assert_eq!(staged.unwrap().key(), StagedKey::Import("core:fs"));
        assert_eq!(none.value_target("core"), None, "core has no values");
        assert_eq!(none.value_target("webhook"), None);

        let aliased = bindings(&[("core:fs", "std_fs")]);
        assert_eq!(aliased.value_target("std_fs"), Some(("fs", None)));
        assert_eq!(
            aliased.value_target("fs"),
            None,
            "imported under another name"
        );
        assert!(
            aliased.value_names().contains(&"std_fs") && aliased.value_names().contains(&"git")
        );

        let schedule = bindings(&[("core:schedule", ""), ("core:webhook", "hook")]);
        assert_eq!(schedule.builtin_kind("daily"), KindOf::Std("daily"));
        assert_eq!(schedule.builtin_kind("hook"), KindOf::Std("webhook"));
        assert_eq!(schedule.builtin_kind("webhook"), KindOf::None);
        assert!(matches!(
            none.builtin_kind("fswatch"),
            KindOf::Staged("fswatch", _)
        ));
        assert_eq!(none.builtin_kind("nightly"), KindOf::None);
        assert!(none
            .service_kind("fswatch", false)
            .is_some_and(|(_, s)| s.is_some()));
        assert_eq!(none.service_kind("fswatch", true), None, "a plugin wins");
        assert_eq!(schedule.service_kind("daily", true), Some(("daily", None)));
        assert_eq!(
            schedule.renamed_kind("webhook"),
            Some(("core:webhook", "hook"))
        );
        assert_eq!(schedule.renamed_kind("daily"), None);
    }

    #[test]
    fn types_resolve_through_their_import_and_old_spellings_are_renamed() {
        let none = bindings(&[]);
        let StdType::Found(
            run,
            Some(Staged::Renamed {
                new, add_import, ..
            }),
        ) = none.std_type(&["afkd", "Run"])
        else {
            panic!("afkd.Run is staged");
        };
        assert_eq!(
            (run, new.as_str(), add_import),
            (Type::Run, "core.Run", true)
        );
        let core = bindings(&[("core", "c"), ("core:webhook", "webhook")]);
        assert_eq!(
            core.std_type(&["c", "Run"]),
            StdType::Found(Type::Run, None)
        );
        let StdType::Found(
            _,
            Some(Staged::Renamed {
                new, add_import, ..
            }),
        ) = core.std_type(&["afkd", "Webhook_Request"])
        else {
            panic!("afkd.Webhook_Request is staged");
        };
        assert_eq!((new.as_str(), add_import), ("webhook.Request", false));
        assert!(matches!(
            core.std_type(&["Process_Result"]),
            StdType::Found(Type::ProcessResult, Some(Staged::Renamed { .. }))
        ));
        assert_eq!(core.std_type(&["core", "Run"]), StdType::NotStd);
        assert_eq!(
            none.std_type(&["fs", "Eror"]),
            StdType::Unknown("fs's only type is fs.Error".into())
        );
        assert!(matches!(
            none.std_type(&["afkd", "Result"]),
            StdType::Unknown(_)
        ));
        assert_eq!(none.std_type(&["kanban", "Card"]), StdType::NotStd);
    }

    #[test]
    fn a_staging_warning_carries_the_note_the_gate_reads() {
        let staged = Staged::Import {
            path: "core:schedule",
            what: "service kind daily".into(),
        };
        let warning = staging_warning(Span::default(), &staged);
        assert_eq!(
            warning.message,
            "service kind daily is not imported in this file"
        );
        assert!(needs_std_import(&warning));
        let mut error = warning.clone();
        error.severity = Severity::Error;
        assert!(!needs_std_import(&error));
    }
}
