//! The std collections (lang-v2 §3.4, §14): `core`, the packages afkd ships, and
//! `vendor`, its compiled-in agent kinds. A file imports a std package by path as it
//! imports a config package or a plugin, `import "core"`, `import "core:fs"` and
//! `import "vendor:claude"`. Beyond the keywords and the prelude nothing is ambient,
//! and no std name is reserved.
//!
//! [`PACKAGES`] is both collections. Each package binds one name in the file that imports
//! it, its default or the import's `as` name; each schedule kind is a package of its own,
//! `core:interval` to `core:manual`, whose kind is that name. A `vendor` package also provides its kind's procs, read off its name
//! as a namespace's functions are: `claude.session_open` (§9.5). A file's [`StdBindings`]
//! are the std imports it made. The resolver and the checker read every std name through
//! the same four lookups here, a value's namespace ([`StdBindings::value_target`]), a
//! service kind ([`StdBindings::service_kind`]), an agent kind
//! ([`StdBindings::agent_kind`]) and a named type ([`StdBindings::std_type`]), so the two
//! cannot disagree.
//!
//! **Missing imports.** A std name a file uses without its import is an error, but it still
//! resolves as it did when it was ambient, so the checker types it: the lookup says so with
//! a [`StdFix`], which the resolver reports as one error per file and missing import
//! ([`std_fix_error`]). The old spellings resolve the same way, each an error naming its
//! new spelling: `afkd.Run` is `core.Run`, the bare `Process_Result` is
//! `core.Process_Result`, `afkd.Webhook_Request` is `webhook.Request` and
//! `core.Claude_Reply` is `claude.Reply`.
//! A name the file imports under another name has no fallback: `import "core:fs" as
//! std_fs` leaves `fs` unknown. The retired `core.Agent` and `core.Reply` are not renamed:
//! every agent and reply type names its kind.

use std::collections::{BTreeMap, BTreeSet};

use crate::diag::{Diagnostic, LabelKind, Severity, Span};
use crate::stdlib;
use crate::suggest::nearest;
use crate::types::{AgentKind, ErrorOf, Type, VENDOR_TYPES};

/// The std collections, by the name an import path starts with: `core`, `core:fs`,
/// `vendor:claude`.
pub const COLLECTIONS: [&str; 2] = ["core", "vendor"];

/// One std package.
#[derive(Debug, PartialEq, Eq)]
pub struct StdPackage {
    /// Its import path: `core`, `core:fs`.
    pub path: &'static str,
    /// The name its import binds when it has no `as`.
    pub binds: &'static str,
    /// The service kinds it provides (§13).
    pub kinds: &'static [&'static str],
    /// The agent kind it provides (§9.2): a `vendor` package's.
    pub agent: Option<&'static str>,
    /// The types it declares, written `<name>.<Type>`.
    pub types: &'static [&'static str],
    /// Whether code reads functions or values off its name (§14): a namespace, which code
    /// still resolves, as an error, where the file does not import it.
    namespace: bool,
}

/// The std collections, `core` first, then `vendor`.
pub const PACKAGES: [StdPackage; 17] = [
    StdPackage {
        path: "core",
        binds: "core",
        kinds: &[],
        agent: None,
        types: &crate::types::CORE_TYPES,
        namespace: false,
    },
    StdPackage {
        path: "core:fs",
        binds: "fs",
        kinds: &[],
        agent: None,
        types: &["Error"],
        namespace: true,
    },
    StdPackage {
        path: "core:git",
        binds: "git",
        kinds: &[],
        agent: None,
        types: &["Error"],
        namespace: true,
    },
    StdPackage {
        path: "core:env",
        binds: "env",
        kinds: &[],
        agent: None,
        types: &[],
        namespace: true,
    },
    StdPackage {
        path: "core:daemon",
        binds: "daemon",
        kinds: &[],
        agent: None,
        types: &["Error"],
        namespace: true,
    },
    StdPackage {
        path: "core:time",
        binds: "time",
        kinds: &[],
        agent: None,
        types: &["Time"],
        namespace: true,
    },
    StdPackage {
        path: "core:strconv",
        binds: "strconv",
        kinds: &[],
        agent: None,
        types: &["Error"],
        namespace: true,
    },
    StdPackage {
        path: "core:json",
        binds: "json",
        kinds: &[],
        agent: None,
        types: &["Error"],
        namespace: true,
    },
    StdPackage {
        path: "core:interval",
        binds: "interval",
        kinds: &["interval"],
        agent: None,
        types: &[],
        namespace: false,
    },
    StdPackage {
        path: "core:daily",
        binds: "daily",
        kinds: &["daily"],
        agent: None,
        types: &[],
        namespace: false,
    },
    StdPackage {
        path: "core:hourly",
        binds: "hourly",
        kinds: &["hourly"],
        agent: None,
        types: &[],
        namespace: false,
    },
    StdPackage {
        path: "core:monthly",
        binds: "monthly",
        kinds: &["monthly"],
        agent: None,
        types: &[],
        namespace: false,
    },
    StdPackage {
        path: "core:manual",
        binds: "manual",
        kinds: &["manual"],
        agent: None,
        types: &[],
        namespace: false,
    },
    StdPackage {
        path: "core:fswatch",
        binds: "fswatch",
        kinds: &["fswatch"],
        agent: None,
        types: &[],
        namespace: false,
    },
    StdPackage {
        path: "core:webhook",
        binds: "webhook",
        kinds: &["webhook"],
        agent: None,
        types: &["Request"],
        namespace: false,
    },
    StdPackage {
        path: "vendor:claude",
        binds: "claude",
        kinds: &[],
        agent: Some("claude"),
        types: &VENDOR_TYPES,
        namespace: false,
    },
    StdPackage {
        path: "vendor:codex",
        binds: "codex",
        kinds: &[],
        agent: Some("codex"),
        types: &VENDOR_TYPES,
        namespace: false,
    },
];

/// The packages of the schedule kinds, in the collection's order (§13).
const SCHEDULE_PACKAGES: [&str; 5] = [
    "core:interval",
    "core:daily",
    "core:hourly",
    "core:monthly",
    "core:manual",
];

/// The retired import path whose five kinds are now [`SCHEDULE_PACKAGES`] (decision 156):
/// its import is the [`schedule_split`] error.
pub(crate) const SCHEDULE: &str = "core:schedule";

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
    PACKAGES.iter().find(|p| p.binds == name)
}

/// The std package that provides service kind `kind`.
fn of_kind(kind: &str) -> Option<&'static StdPackage> {
    PACKAGES.iter().find(|p| p.kinds.contains(&kind))
}

/// The std package that provides agent kind `kind`.
fn of_agent(kind: &str) -> Option<&'static StdPackage> {
    PACKAGES.iter().find(|p| p.agent == Some(kind))
}

/// The names the std imports bind by default, in the collections' order: `core`, `fs`,
/// `git`, `env`, `daemon`, `time`, `strconv`, `json`, `interval`, `daily`, `hourly`,
/// `monthly`, `manual`, `fswatch`, `webhook`, `claude`, `codex`.
pub fn std_names() -> Vec<&'static str> {
    PACKAGES.iter().map(|p| p.binds).collect()
}

/// Every std import path, in the collections' order.
pub fn paths() -> Vec<&'static str> {
    PACKAGES.iter().map(|p| p.path).collect()
}

/// Whether an import path names a std package rather than a config package: `core`,
/// or any path with a `:`, which a directory's never has.
pub(crate) fn is_std_path(path: &str) -> bool {
    path == COLLECTIONS[0] || path.contains(':')
}

/// The std package import path `path` names, or the error at `span` saying why it names
/// none: an unknown collection, or no such package in its collection.
pub(crate) fn find(path: &str, span: Span) -> Result<&'static StdPackage, Diagnostic> {
    if let Some(package) = package(path) {
        return Ok(package);
    }
    let collection = path.split(':').next().unwrap_or(path);
    if !COLLECTIONS.contains(&collection) {
        return Err(
            Diagnostic::error(span, format!("unknown collection \"{collection}\"")).hint(
                "std packages come from core, as in import \"core:fs\", and agent kinds from \
                 vendor, as in import \"vendor:claude\"",
            ),
        );
    }
    let all: Vec<&str> = paths()
        .into_iter()
        .filter(|p| p.split(':').next() == Some(collection))
        .collect();
    let (what, listed) = match collection {
        "vendor" => ("vendor package", "the vendor packages are"),
        _ => ("std package", "the core packages are"),
    };
    let diagnostic = Diagnostic::error(span, format!("unknown {what} \"{path}\""));
    let diagnostic = match nearest(path, &all) {
        Some(near) => diagnostic.hint(format!("did you mean import \"{near}\"?")),
        None => diagnostic.hint("import one of the packages the note lists"),
    };
    Err(diagnostic.note(format!("{listed} {}", all.join(", "))))
}

/// The error for `import "core:schedule"` at `span`, whose hint writes `paths`, the
/// imports of the schedule kinds the file writes bare, in their place.
pub(crate) fn schedule_split(span: Span, paths: &[&str]) -> Diagnostic {
    let hint = if paths.is_empty() {
        "delete this import".to_string()
    } else {
        let imports: Vec<String> = paths.iter().map(|p| format!("import \"{p}\"")).collect();
        format!("write {}", imports.join("; "))
    };
    Diagnostic::error(
        span,
        format!("\"{SCHEDULE}\" was split so that each schedule kind is its own package"),
    )
    .hint(hint)
    .note(format!(
        "the schedule kinds' packages are {}",
        SCHEDULE_PACKAGES.join(", ")
    ))
}

/// The name to suggest after `as` for std package `package`: `std_fs`, and
/// `claude_agent` for an agent kind.
pub(crate) fn alias_for(package: &StdPackage) -> String {
    match package.agent {
        Some(kind) => format!("{kind}_agent"),
        None => format!("std_{}", package.binds),
    }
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
    if package.types.contains(&member) {
        return Some(
            Diagnostic::error(whole, format!("{name}.{member} is a type, not a value")).hint(
                format!("write it where a type goes, as in p: {name}.{member}"),
            ),
        );
    }
    let hint = match nearest(member, &stdlib::members(ns)) {
        Some(near) => format!("did you mean \"{name}.{near}\"?"),
        None => declares_only(package, name),
    };
    Some(Diagnostic::error(at, format!("std package {name} has no value \"{member}\"")).hint(hint))
}

/// What `package`, which declares no values and which the file binds as `name`, declares
/// instead: `core declares only types, such as core.Run`, or for a vendor package its
/// kind, its types and its procs.
fn declares_only(package: &StdPackage, name: &str) -> String {
    // A package with a name binds it to its one kind.
    let kinds = if package.agent.is_some() {
        Some(format!("agent kind {name}"))
    } else {
        (!package.kinds.is_empty()).then(|| format!("service kind {name}"))
    };
    let types = match package.types {
        [] => None,
        [only] => Some(format!("type {name}.{only}")),
        [first, ..] => Some(format!("types, such as {name}.{first}")),
    };
    let procs: Vec<String> = stdlib::members(package.binds)
        .iter()
        .map(|p| format!("{name}.{p}"))
        .collect();
    let procs = match procs.as_slice() {
        [] => None,
        [only] => Some(format!("the proc {only}")),
        all => Some(format!("the procs {}", all.join(", "))),
    };
    let what: Vec<String> = kinds.into_iter().chain(types).chain(procs).collect();
    let listed = match what.as_slice() {
        [head @ .., last] if head.len() > 1 => format!("{}, and {last}", head.join(", ")),
        _ => what.join(" and "),
    };
    format!("{name} declares only {listed}")
}

/// The std imports of one file (§3.4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StdBindings {
    /// Each name a std import binds, with that package's path and the span of the name:
    /// the `as` name, or the path.
    bound: BTreeMap<String, (&'static str, Span)>,
    /// The path of every std package the file imports, whatever name it is under.
    imported: BTreeSet<&'static str>,
    /// Whether the file imports the retired `core:schedule`, whose error stands for the
    /// imports of the schedule kinds it writes bare.
    retired: bool,
}

impl StdBindings {
    /// Records that the file imports `path`.
    pub(crate) fn import(&mut self, path: &'static str) {
        self.imported.insert(path);
    }

    /// Records that the file imports the retired `core:schedule`.
    pub(crate) fn import_retired(&mut self) {
        self.retired = true;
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
            .map_or(package.binds, |(name, _)| name.as_str())
    }

    /// The std namespace `name` names in the file, by its default name (`fs` for
    /// `std_fs`), after the file's own names, packages and plugins: a std import bound
    /// to it, or a namespace whose package the file does not import under any name,
    /// which is [`StdFix`].
    pub(crate) fn value_target(&self, name: &str) -> Option<(&'static str, Option<StdFix>)> {
        if let Some(package) = self.bound(name) {
            return Some((package.binds, None));
        }
        let package = by_name(name).filter(|p| p.namespace && !self.imports(p.path))?;
        let fix = StdFix::Import {
            path: package.path,
            what: name.to_string(),
        };
        Some((package.binds, Some(fix)))
    }

    /// The names code may read a std namespace by in the file, for a did-you-mean: its
    /// bound ones, and the unimported namespaces.
    pub(crate) fn value_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.names().collect();
        for package in PACKAGES.iter().filter(|p| p.namespace) {
            if !self.imports(package.path) && !names.contains(&package.binds) {
                names.push(package.binds);
            }
        }
        names
    }

    /// The compiled-in service kind `service(name)` names in the file, by its canonical
    /// name, and its fix when the file does not import it; `plugin` when the file imports
    /// a plugin as `name`, which wins over a kind of a std package the file does not
    /// import. Beside the retired `core:schedule`, the schedule kinds its error writes the
    /// imports of resolve as imported.
    pub(crate) fn service_kind(
        &self,
        name: &str,
        plugin: bool,
    ) -> Option<(&'static str, Option<StdFix>)> {
        match self.builtin_kind(name) {
            KindOf::Std(kind) => Some((kind, None)),
            KindOf::Unimported(kind, fix) if !plugin => Some((kind, Some(fix))),
            KindOf::Unimported(..) | KindOf::None => None,
        }
    }

    /// The compiled-in agent kind `agent(name)` names in the file, by its canonical
    /// name, and its fix when the file does not import it: a `vendor` import bound to
    /// `name`, or the kind of that default name when the file imports its package under no
    /// name and imports no plugin as `name` (`plugin`), which wins over it.
    pub(crate) fn agent_kind(
        &self,
        name: &str,
        plugin: bool,
    ) -> Option<(&'static str, Option<StdFix>)> {
        if let Some(package) = self.bound(name) {
            return package.agent.map(|kind| (kind, None));
        }
        let package = of_agent(name).filter(|p| !plugin && !self.imports(p.path))?;
        let fix = StdFix::Import {
            path: package.path,
            what: format!("agent kind {name}"),
        };
        package.agent.map(|kind| (kind, Some(fix)))
    }

    /// The import path and bound name of the std package providing service or agent
    /// kind `kind`, when the file imports it under another name: `service(webhook)`
    /// beside `import "core:webhook" as hook`, `agent(claude)` beside
    /// `import "vendor:claude" as claude_agent`.
    pub(crate) fn renamed_kind(&self, kind: &str) -> Option<(&'static str, &str)> {
        let package = of_kind(kind)
            .or_else(|| of_agent(kind))
            .filter(|p| self.imports(p.path))?;
        let bound = self.name_of(package);
        (bound != kind).then_some((package.path, bound))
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

    /// The package of schedule kind `name` when the file writes it bare and the
    /// [`schedule_split`] error writes its import: the file neither imports the package
    /// under any name nor binds `name` to a std package.
    pub(crate) fn retired_kind(&self, name: &str) -> Option<&'static StdPackage> {
        of_kind(name).filter(|p| {
            SCHEDULE_PACKAGES.contains(&p.path)
                && !self.imports(p.path)
                && self.bound(name).is_none()
        })
    }

    /// The import paths of the schedule kinds among `kinds` the file writes bare
    /// ([`retired_kind`](Self::retired_kind)), once each, in the collection's order.
    pub(crate) fn retired_imports<'k>(
        &self,
        kinds: impl IntoIterator<Item = &'k str>,
    ) -> Vec<&'static str> {
        let wanted: BTreeSet<&str> = kinds
            .into_iter()
            .filter_map(|kind| self.retired_kind(kind))
            .map(|p| p.path)
            .collect();
        SCHEDULE_PACKAGES
            .into_iter()
            .filter(|path| wanted.contains(path))
            .collect()
    }

    /// What one-segment `service(name)` is among the std kinds of the file.
    fn builtin_kind(&self, name: &str) -> KindOf {
        if let Some(package) = self.bound(name) {
            return match package.kinds.first() {
                Some(kind) => KindOf::Std(kind),
                None => KindOf::None,
            };
        }
        match of_kind(name) {
            Some(package) if self.retired && self.retired_kind(name).is_some() => {
                KindOf::Std(kind_in(package, name))
            }
            Some(package) if !self.imports(package.path) => KindOf::Unimported(
                kind_in(package, name),
                StdFix::Import {
                    path: package.path,
                    what: format!("service kind {name}"),
                },
            ),
            _ => KindOf::None,
        }
    }

    /// The std type `segments` name in the file, once they are known to name no struct,
    /// enum, package or plugin of the file's: a type of a std import bound to the first
    /// segment, of a std package the file does not import ([`StdFix`]), or an old
    /// spelling ([`StdFix`]); else the hint for an unknown one, or [`StdType::NotStd`].
    pub(crate) fn std_type(&self, segments: &[&str]) -> StdType {
        match segments {
            [name, ty] => {
                if let Some(package) = self.bound(name) {
                    return self.type_in(package, name, ty, None);
                }
                if *name == "afkd" {
                    return self.afkd_type(ty);
                }
                match by_name(name).filter(|p| !self.imports(p.path)) {
                    Some(package) => {
                        let fix = StdFix::Import {
                            path: package.path,
                            what: name.to_string(),
                        };
                        self.type_in(package, name, ty, Some(fix))
                    }
                    None => StdType::NotStd,
                }
            }
            ["Process_Result"] => self.renamed("Process_Result", known("core"), "Process_Result"),
            _ => StdType::NotStd,
        }
    }

    /// Type `ty` of `package`, which the file names `name`, with `fix` when it has one; a
    /// retired agent type of `core` is the error or rename [`agent_type`](Self::agent_type) says.
    fn type_in(
        &self,
        package: &'static StdPackage,
        name: &str,
        ty: &str,
        fix: Option<StdFix>,
    ) -> StdType {
        if package.path == "core" {
            if let Some(found) = self.agent_type(&format!("{name}.{ty}"), ty) {
                return found;
            }
        }
        match type_of(package, ty) {
            Some(found) => StdType::Found(found, fix),
            None => StdType::Unknown(types_hint(package, name, ty)),
        }
    }

    /// `old`, the `core` or `afkd` spelling of agent type `ty`, which moved to its kind's
    /// package: `core.Claude_Reply` is `claude.Reply`; `core.Agent` and `core.Reply`,
    /// which named no kind, are gone. `None` for any other type.
    fn agent_type(&self, old: &str, ty: &str) -> Option<StdType> {
        let removed = |what: &str, suffix: &str| {
            StdType::Unknown(format!(
                "{what}'s type names its kind: claude.{suffix} from import \"vendor:claude\", \
                 codex.{suffix} from import \"vendor:codex\", or a plugin worker kind's \
                 <leaf>.{suffix}"
            ))
        };
        Some(match ty {
            "Agent" => removed("an agent", "Agent"),
            "Reply" => removed("a reply", "Reply"),
            "Claude_Reply" => self.renamed(old, known("vendor:claude"), "Reply"),
            "Codex_Reply" => self.renamed(old, known("vendor:codex"), "Reply"),
            _ => return None,
        })
    }

    /// `afkd.<ty>`, the old spelling of a `core` type or of `webhook.Request`.
    fn afkd_type(&self, ty: &str) -> StdType {
        let old = format!("afkd.{ty}");
        if let Some(found) = self.agent_type(&old, ty) {
            return found;
        }
        match ty {
            "Result" => StdType::Unknown(
                "a call that can fail returns its package's error, nil when it worked: \
                 fs.Error, git.Error, daemon.Error, strconv.Error, json.Error, or \
                 <plugin>.Error for a plugin's actions"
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
        let fix = StdFix::Rename {
            old: old.to_string(),
            new: format!("{}.{ty}", self.name_of(package)),
            path: package.path,
            add_import: !self.imports(package.path),
        };
        StdType::Found(found, Some(fix))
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
    if let Some(kind) = package.agent {
        return match ty {
            "Agent" => Some(Type::Agent(AgentKind::Vendor(kind))),
            "Session" => Some(Type::Session(AgentKind::Vendor(kind))),
            _ => Some(Type::Reply(AgentKind::Vendor(kind))),
        };
    }
    match package.path {
        "core" => Type::core(ty),
        "core:webhook" => Some(Type::WebhookRequest),
        "core:time" => Some(Type::Time),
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
    /// A std type, and its fix if it is not imported or an old spelling.
    Found(Type, Option<StdFix>),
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
    Unimported(&'static str, StdFix),
    /// No std kind.
    None,
}

/// A std name a file uses without its import, or an old spelling of one: an error whose
/// hint is the fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StdFix {
    /// A name of the std package at `path`, which the file does not import: `what` is
    /// how the error names it, `fs` or `service kind daily`.
    Import { path: &'static str, what: String },
    /// An old spelling, `old`, of what the file writes `new`, from the std package at
    /// `path`; `add_import` when the file does not import it.
    Rename {
        old: String,
        new: String,
        path: &'static str,
        add_import: bool,
    },
}

impl StdFix {
    /// What one error per file covers, so a file is told once of each.
    pub(crate) fn key(&self) -> StdFixKey {
        match self {
            StdFix::Import { path, .. } => StdFixKey::Import(path),
            StdFix::Rename { old, .. } => StdFixKey::Rename(old.clone()),
        }
    }
}

/// What one missing-import or old-spelling error per file covers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StdFixKey {
    /// A missing import, by its path.
    Import(&'static str),
    /// An old spelling, by itself.
    Rename(String),
}

/// What every missing-import or old-spelling error notes, and [`needs_std_import`] looks
/// for: of either collection, `core` or `vendor`.
const IMPORT_NOTE: &str = "a name from a std collection needs its import in each file that uses it";

/// The error for `fix`, a missing import or an old spelling, first used at `span`.
pub(crate) fn std_fix_error(span: Span, fix: &StdFix) -> Diagnostic {
    let diagnostic = match fix {
        StdFix::Import { path, what } => {
            Diagnostic::error(span, format!("{what} is not imported in this file"))
                .hint(format!("add import \"{path}\" at the top of the file"))
        }
        StdFix::Rename {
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
            Diagnostic::error(span, format!("{old} is now {new}")).hint(hint)
        }
    };
    diagnostic.note(IMPORT_NOTE)
}

/// Whether `diagnostic` is a missing std import or an old spelling of a std name. The
/// repo's own files and examples must give none.
pub fn needs_std_import(diagnostic: &Diagnostic) -> bool {
    diagnostic.severity == Severity::Error
        && diagnostic
            .labels
            .iter()
            .any(|l| l.kind == LabelKind::Note && l.message == IMPORT_NOTE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AgentKind, CORE_TYPES};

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
                "core:time",
                "core:strconv",
                "core:json",
                "core:interval",
                "core:daily",
                "core:hourly",
                "core:monthly",
                "core:manual",
                "core:fswatch",
                "core:webhook",
                "vendor:claude",
                "vendor:codex"
            ]
        );
        assert_eq!(
            std_names(),
            [
                "core", "fs", "git", "env", "daemon", "time", "strconv", "json", "interval",
                "daily", "hourly", "monthly", "manual", "fswatch", "webhook", "claude", "codex"
            ]
        );
        let agents: Vec<&str> = PACKAGES.iter().filter_map(|p| p.agent).collect();
        assert_eq!(
            agents,
            crate::schema::AGENT_KINDS,
            "every compiled agent kind has one vendor package"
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
        for path in SCHEDULE_PACKAGES {
            let package = known(path);
            assert_eq!(
                (package.kinds, package.agent, package.namespace),
                (&[package.binds][..], None, false),
                "{path} is core:fswatch's shape"
            );
        }
        assert_eq!(package(SCHEDULE), None, "the retired path names no package");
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
        assert_eq!(
            type_of(package("core:time").unwrap(), "Time").map(|t| t.to_string()),
            Some("time.Time".into())
        );
        for (path, ty, shown) in [
            ("vendor:claude", "Agent", "claude.Agent"),
            ("vendor:claude", "Reply", "claude.Reply"),
            ("vendor:codex", "Reply", "codex.Reply"),
        ] {
            assert_eq!(
                type_of(package(path).unwrap(), ty).map(|t| t.to_string()),
                Some(shown.into())
            );
        }
    }

    #[test]
    fn a_path_names_a_package_or_says_why_not() {
        assert!(is_std_path("core") && is_std_path("vendor:claude") && !is_std_path("lib/core"));
        assert_eq!(find("core:git", Span::default()).unwrap().binds, "git");
        let near = find("core:gti", Span::default()).unwrap_err();
        assert_eq!(near.message, "unknown std package \"core:gti\"");
        assert_eq!(near.labels[0].message, "did you mean import \"core:git\"?");
        assert!(near.labels[1]
            .message
            .starts_with("the core packages are core, core:fs"));
        assert_eq!(
            find("vendor:codex", Span::default()).unwrap().agent,
            Some("codex")
        );
        let gemini = find("vendor:gemini", Span::default()).unwrap_err();
        assert_eq!(gemini.message, "unknown vendor package \"vendor:gemini\"");
        assert_eq!(
            gemini.labels[1].message,
            "the vendor packages are vendor:claude, vendor:codex"
        );
        let near = find("vendor:claud", Span::default()).unwrap_err();
        assert_eq!(
            near.labels[0].message,
            "did you mean import \"vendor:claude\"?"
        );
        let split = find("core:dialy", Span::default()).unwrap_err();
        assert_eq!(
            split.labels[0].message,
            "did you mean import \"core:daily\"?"
        );
        assert_eq!(
            split.labels[1].message,
            "the core packages are core, core:fs, core:git, core:env, core:daemon, core:time, \
             core:strconv, core:json, core:interval, core:daily, core:hourly, core:monthly, \
             core:manual, core:fswatch, core:webhook"
        );
        let acme = find("acme:x", Span::default()).unwrap_err();
        assert_eq!(acme.message, "unknown collection \"acme\"");
        assert_eq!(alias_for(known("vendor:claude")), "claude_agent");
        assert_eq!(alias_for(known("core:fs")), "std_fs");
        assert_eq!(alias_for(known("core:daily")), "std_daily");
    }

    #[test]
    fn agent_kinds_resolve_through_their_vendor_import_or_need_it() {
        let none = bindings(&[]);
        let (kind, fix) = none.agent_kind("claude", false).unwrap();
        assert_eq!(kind, "claude");
        assert_eq!(
            fix.unwrap(),
            StdFix::Import {
                path: "vendor:claude",
                what: "agent kind claude".into()
            }
        );
        assert_eq!(none.agent_kind("claude", true), None, "a plugin wins");
        assert_eq!(none.agent_kind("gemini", false), None);
        assert_eq!(none.agent_kind("fs", false), None, "fs is no agent kind");

        let aliased = bindings(&[("vendor:claude", "claude_agent"), ("vendor:codex", "codex")]);
        assert_eq!(
            aliased.agent_kind("claude_agent", false),
            Some(("claude", None))
        );
        assert_eq!(aliased.agent_kind("codex", true), Some(("codex", None)));
        assert_eq!(
            aliased.agent_kind("claude", false),
            None,
            "imported under another name"
        );
        assert_eq!(
            aliased.renamed_kind("claude"),
            Some(("vendor:claude", "claude_agent"))
        );
        assert_eq!(aliased.renamed_kind("codex"), None);
        let reply = Type::Reply(AgentKind::Vendor("claude"));
        assert_eq!(
            aliased.std_type(&["claude_agent", "Reply"]),
            StdType::Found(reply.clone(), None)
        );
        assert!(matches!(
            none.std_type(&["claude", "Reply"]),
            StdType::Found(
                _,
                Some(StdFix::Import {
                    path: "vendor:claude",
                    ..
                })
            )
        ));
    }

    #[test]
    fn retired_core_agent_types_are_renamed_or_removed() {
        let claude = Type::Reply(AgentKind::Vendor("claude"));
        for (imports, written) in [
            (&[][..], ["core", "Claude_Reply"]),
            (&[("core", "core")][..], ["core", "Claude_Reply"]),
            (&[("core", "c")][..], ["c", "Claude_Reply"]),
            (&[][..], ["afkd", "Claude_Reply"]),
        ] {
            let std = bindings(imports);
            let StdType::Found(
                ty,
                Some(StdFix::Rename {
                    old,
                    new,
                    path,
                    add_import,
                }),
            ) = std.std_type(&written)
            else {
                panic!("{written:?} is renamed");
            };
            assert_eq!(ty, claude);
            assert_eq!(old, written.join("."));
            assert_eq!(
                (new.as_str(), path, add_import),
                ("claude.Reply", "vendor:claude", true)
            );
        }
        let imported = bindings(&[("vendor:codex", "cx")]);
        let StdType::Found(
            _,
            Some(StdFix::Rename {
                new, add_import, ..
            }),
        ) = imported.std_type(&["afkd", "Codex_Reply"])
        else {
            panic!("afkd.Codex_Reply is renamed");
        };
        assert_eq!((new.as_str(), add_import), ("cx.Reply", false));
        for written in [
            ["core", "Agent"],
            ["afkd", "Agent"],
            ["core", "Reply"],
            ["afkd", "Reply"],
        ] {
            let StdType::Unknown(hint) = bindings(&[("core", "core")]).std_type(&written) else {
                panic!("{written:?} is removed");
            };
            assert!(
                hint.contains("claude.") && hint.contains("<leaf>."),
                "{hint}"
            );
        }
    }

    #[test]
    fn names_resolve_through_their_import_or_need_it() {
        let none = bindings(&[]);
        let (ns, fix) = none.value_target("fs").unwrap();
        assert_eq!(ns, "fs");
        assert_eq!(fix.unwrap().key(), StdFixKey::Import("core:fs"));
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

        let kinds = bindings(&[
            ("core:daily", "daily"),
            ("core:interval", "every"),
            ("core:webhook", "hook"),
        ]);
        assert_eq!(kinds.builtin_kind("daily"), KindOf::Std("daily"));
        assert_eq!(kinds.builtin_kind("every"), KindOf::Std("interval"));
        assert_eq!(kinds.builtin_kind("hook"), KindOf::Std("webhook"));
        assert_eq!(kinds.builtin_kind("webhook"), KindOf::None);
        assert_eq!(kinds.builtin_kind("interval"), KindOf::None);
        assert!(matches!(
            none.builtin_kind("fswatch"),
            KindOf::Unimported("fswatch", _)
        ));
        assert!(matches!(
            none.builtin_kind("hourly"),
            KindOf::Unimported(
                "hourly",
                StdFix::Import {
                    path: "core:hourly",
                    ..
                }
            )
        ));
        assert_eq!(none.builtin_kind("nightly"), KindOf::None);
        assert!(none
            .service_kind("fswatch", false)
            .is_some_and(|(_, s)| s.is_some()));
        assert_eq!(none.service_kind("fswatch", true), None, "a plugin wins");
        assert_eq!(none.service_kind("daily", true), None, "a plugin wins");
        assert_eq!(kinds.service_kind("daily", true), Some(("daily", None)));
        assert_eq!(
            kinds.renamed_kind("webhook"),
            Some(("core:webhook", "hook"))
        );
        assert_eq!(
            kinds.renamed_kind("interval"),
            Some(("core:interval", "every"))
        );
        assert_eq!(kinds.renamed_kind("daily"), None);
    }

    #[test]
    fn the_retired_schedule_import_stands_for_the_kinds_written_bare() {
        let mut retired = bindings(&[("core:manual", "manual"), ("core:interval", "every")]);
        retired.import_retired();
        assert_eq!(retired.builtin_kind("daily"), KindOf::Std("daily"));
        assert_eq!(retired.service_kind("daily", true), Some(("daily", None)));
        assert_eq!(retired.builtin_kind("manual"), KindOf::Std("manual"));
        assert_eq!(
            retired.builtin_kind("interval"),
            KindOf::None,
            "imported under another name"
        );
        assert!(matches!(
            retired.builtin_kind("fswatch"),
            KindOf::Unimported("fswatch", _)
        ));
        assert_eq!(
            retired.retired_imports(["manual", "monthly", "daily", "daily", "fswatch", "interval"]),
            ["core:daily", "core:monthly"]
        );
        assert_eq!(
            retired.retired_imports(["fswatch", "every"]),
            [] as [&str; 0]
        );
        let split = schedule_split(Span::default(), &["core:daily", "core:monthly"]);
        assert_eq!(
            split.message,
            "\"core:schedule\" was split so that each schedule kind is its own package"
        );
        assert_eq!(
            split.labels[0].message,
            "write import \"core:daily\"; import \"core:monthly\""
        );
        assert_eq!(
            split.labels[1].message,
            "the schedule kinds' packages are core:interval, core:daily, core:hourly, \
             core:monthly, core:manual"
        );
        assert_eq!(
            schedule_split(Span::default(), &[]).labels[0].message,
            "delete this import"
        );
    }

    #[test]
    fn types_resolve_through_their_import_and_old_spellings_are_renamed() {
        let none = bindings(&[]);
        let StdType::Found(
            run,
            Some(StdFix::Rename {
                new, add_import, ..
            }),
        ) = none.std_type(&["afkd", "Run"])
        else {
            panic!("afkd.Run is renamed");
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
            Some(StdFix::Rename {
                new, add_import, ..
            }),
        ) = core.std_type(&["afkd", "Webhook_Request"])
        else {
            panic!("afkd.Webhook_Request is renamed");
        };
        assert_eq!((new.as_str(), add_import), ("webhook.Request", false));
        assert!(matches!(
            core.std_type(&["Process_Result"]),
            StdType::Found(Type::ProcessResult, Some(StdFix::Rename { .. }))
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
    fn a_missing_import_is_an_error_carrying_the_note_the_gate_reads() {
        let fix = StdFix::Import {
            path: "core:daily",
            what: "service kind daily".into(),
        };
        let error = std_fix_error(Span::default(), &fix);
        assert_eq!(error.severity, Severity::Error);
        assert_eq!(
            error.message,
            "service kind daily is not imported in this file"
        );
        assert!(needs_std_import(&error));
        let mut warning = error.clone();
        warning.severity = Severity::Warning;
        assert!(!needs_std_import(&warning));
    }
}
