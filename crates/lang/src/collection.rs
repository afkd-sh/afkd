//! The std collections (lang-v2 §3.4, §14): `std`, the library, `service`, its compiled-in
//! service kinds, and `agent`, the agent kinds the load declares, beside `afkd`, the
//! runtime's own package, each imported by path as any package is. Nothing
//! beyond the keywords and the prelude is ambient. The resolver and the checker read every
//! std name through the four lookups of [`StdBindings`], so the two cannot disagree. A std
//! name used without its import, or an old spelling, still resolves so the checker can
//! type it, and is reported once per file as a [`StdFix`].

use std::collections::{BTreeMap, BTreeSet};

use crate::agent::{self, AgentDecl};
use crate::diag::{Diagnostic, LabelKind, Severity, Span};
use crate::stdlib;
use crate::suggest::nearest;
use crate::types::{AgentKind, ErrorOf, Type, EFFORT_TYPE};

/// The std collections, by the name an import path starts with: `std:fs`, `service:daily`,
/// `agent:claude`.
pub const COLLECTIONS: [&str; 3] = ["std", "service", "agent"];

/// The import path of the runtime's own package, which is in no collection: `afkd`.
pub(crate) const RUNTIME: &str = "afkd";

/// The retired import paths of the runtime's own package, each the [`runtime_moved`] error.
const RETIRED_RUNTIME: [&str; 2] = ["core", "core:daemon"];

/// One package of `afkd`, `std` or `service`; an `agent` package is its kind's
/// [`AgentDecl`].
#[derive(Debug, PartialEq, Eq)]
pub struct StdPackage {
    /// Its import path: `afkd`, `std:fs`.
    pub path: &'static str,
    /// The name its import binds when it has no `as`.
    pub binds: &'static str,
    /// The service kind it provides (§13), which is that name: a `service` package's.
    pub kind: Option<&'static str>,
    /// The types it declares, written `<name>.<Type>`.
    pub types: &'static [&'static str],
    /// Whether code reads functions or values off its name, a namespace, which still
    /// resolves, as an error, without its import.
    namespace: bool,
}

/// A std package of any collection: one of [`PACKAGES`], or the `agent` package of a kind
/// the load declares, which binds the kind's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageRef {
    /// A package of `afkd`, `std` or `service`.
    Std(&'static StdPackage),
    /// The `agent` package of a declared kind.
    Agent(&'static AgentDecl),
}

impl PackageRef {
    /// Its import path: `afkd`, `std:fs`, `agent:claude`.
    #[must_use]
    pub fn path(self) -> &'static str {
        match self {
            Self::Std(package) => package.path,
            Self::Agent(decl) => &decl.path,
        }
    }

    /// The name its import binds when it has no `as`.
    #[must_use]
    pub fn binds(self) -> &'static str {
        match self {
            Self::Std(package) => package.binds,
            Self::Agent(decl) => &decl.kind,
        }
    }

    /// The service kind it provides (§13): a `service` package's.
    #[must_use]
    pub fn kind(self) -> Option<&'static str> {
        match self {
            Self::Std(package) => package.kind,
            Self::Agent(_) => None,
        }
    }

    /// The agent kind it provides (§9.2): an `agent` package's.
    #[must_use]
    pub fn agent(self) -> Option<&'static AgentDecl> {
        match self {
            Self::Std(_) => None,
            Self::Agent(decl) => Some(decl),
        }
    }

    /// The types it declares, written `<name>.<Type>`.
    #[must_use]
    pub fn types(self) -> Vec<&'static str> {
        match self {
            Self::Std(package) => package.types.to_vec(),
            Self::Agent(decl) => decl.types.iter().map(String::as_str).collect(),
        }
    }

    /// Whether code reads functions or values off its name; an agent package's name is
    /// its kind's.
    fn namespace(self) -> bool {
        match self {
            Self::Std(package) => package.namespace,
            Self::Agent(_) => false,
        }
    }
}

/// An `afkd` or `std` package, which provides no kind.
const fn std_package(
    path: &'static str,
    binds: &'static str,
    types: &'static [&'static str],
    namespace: bool,
) -> StdPackage {
    StdPackage {
        path,
        binds,
        kind: None,
        types,
        namespace,
    }
}

/// A `service` package, whose one service kind is the name it binds.
const fn kind(path: &'static str, binds: &'static str) -> StdPackage {
    StdPackage {
        kind: Some(binds),
        ..std_package(path, binds, &[], false)
    }
}

/// The packages of `afkd`, `std` and `service`, in that order; the `agent` packages, which
/// come after them, are the load's declared kinds'.
pub const PACKAGES: [StdPackage; 26] = [
    std_package(RUNTIME, "afkd", &crate::types::AFKD_TYPES, true),
    std_package("std:fs", "fs", &["Error", "Stat"], true),
    std_package("std:git", "git", &["Error"], true),
    std_package("std:env", "env", &[], true),
    std_package("std:time", "time", &["Time", "Error"], true),
    std_package("std:int", "int", &["Error"], true),
    std_package("std:float", "float", &["Error"], true),
    std_package("std:bool", "bool", &["Error"], true),
    std_package("std:json", "json", &["Error"], true),
    std_package("std:io", "io", &[], true),
    std_package("std:os", "os", &[], true),
    std_package("std:re", "re", &["Error"], true),
    std_package("std:math", "math", &[], true),
    std_package("std:csv", "csv", &["Error"], true),
    std_package("std:http", "http", &["Error", "Response"], true),
    std_package("std:path", "path", &[], true),
    std_package("std:str", "str", &[], true),
    std_package("std:rnd", "rnd", &[], true),
    std_package("std:fn", "fn", &[], true),
    kind("service:interval", "interval"),
    kind("service:daily", "daily"),
    kind("service:hourly", "hourly"),
    kind("service:monthly", "monthly"),
    kind("service:manual", "manual"),
    kind("service:fswatch", "fswatch"),
    StdPackage {
        types: &["Request"],
        ..kind("service:webhook", "webhook")
    },
];

/// The packages of the schedule kinds, in the collection's order (§13).
const SCHEDULE_PACKAGES: [&str; 5] = [
    "service:interval",
    "service:daily",
    "service:hourly",
    "service:monthly",
    "service:manual",
];

/// The retired import path whose five kinds live in [`SCHEDULE_PACKAGES`]; importing it
/// is the [`schedule_split`] error.
pub(crate) const SCHEDULE: &str = "core:schedule";

/// Every std package, [`PACKAGES`] and then `agents`' packages.
pub(crate) fn all(agents: &'static [AgentDecl]) -> impl Iterator<Item = PackageRef> {
    (PACKAGES.iter().map(PackageRef::Std)).chain(agents.iter().map(PackageRef::Agent))
}

/// The std package at import path `path`, `agents` declaring the agent kinds.
#[must_use]
pub fn package(path: &str, agents: &'static [AgentDecl]) -> Option<PackageRef> {
    all(agents).find(|p| p.path() == path)
}

/// The package of [`PACKAGES`] at `path`, which the collection is known to have.
fn known(path: &str) -> &'static StdPackage {
    PACKAGES
        .iter()
        .find(|p| p.path == path)
        .unwrap_or_else(|| panic!("the collection has {path}"))
}

/// The std package whose import binds `name` by default.
fn by_name(name: &str, agents: &'static [AgentDecl]) -> Option<PackageRef> {
    all(agents).find(|p| p.binds() == name)
}

/// The enum type `ty` of the std package bound as `ns`, read as `ns.ty.member` (§5.2): an
/// agent package's `Effort`; `None` for any other type or name.
pub(crate) fn std_enum(ns: &str, ty: &str, agents: &'static [AgentDecl]) -> Option<Type> {
    type_of(by_name(ns, agents)?, ty).filter(|ty| matches!(ty, Type::Enum(_)))
}

/// The std package that provides service kind `kind`.
fn of_kind(kind: &str) -> Option<&'static StdPackage> {
    PACKAGES.iter().find(|p| p.kind == Some(kind))
}

/// The names the std imports bind by default, in the collections' order: `afkd`, `fs`,
/// `git`, `env`, `time`, `int`, `float`, `bool`, `json`, `io`, `os`, `re`, `math`, `csv`,
/// `http`, `path`, `str`, `rnd`, `fn`, `interval`, `daily`, `hourly`, `monthly`, `manual`,
/// `fswatch`, `webhook`, then the kinds `agents` declares.
#[must_use]
pub fn std_names(agents: &'static [AgentDecl]) -> Vec<&'static str> {
    all(agents).map(PackageRef::binds).collect()
}

/// Every std import path, in the collections' order, `agents` declaring the agent kinds.
#[must_use]
pub fn paths(agents: &'static [AgentDecl]) -> Vec<&'static str> {
    all(agents).map(PackageRef::path).collect()
}

/// Whether an import path names a std package rather than a config package: `afkd`, its
/// retired name `core`, or any path with a `:`, which a directory's never has.
pub(crate) fn is_std_path(path: &str) -> bool {
    path == RUNTIME || path == RETIRED_RUNTIME[0] || path.contains(':')
}

/// The std package import path `path` names, or the error at `span` saying why it names
/// none: an unknown collection, or no such package in its collection.
pub(crate) fn find(
    path: &str,
    span: Span,
    agents: &'static [AgentDecl],
) -> Result<PackageRef, Diagnostic> {
    if let Some(package) = package(path, agents) {
        return Ok(package);
    }
    let collection = path.split(':').next().unwrap_or(path);
    if !COLLECTIONS.contains(&collection) {
        let agent = agents
            .first()
            .map_or_else(String::new, |d| format!(", as in import \"{}\"", d.path));
        return Err(
            Diagnostic::error(span, format!("unknown collection \"{collection}\"")).hint(format!(
                "the library comes from std, as in import \"std:fs\", service kinds from \
                 service, as in import \"service:daily\", and agent kinds from agent{agent}; \
                 the runtime's own package is import \"afkd\""
            )),
        );
    }
    let all: Vec<&str> = paths(agents)
        .into_iter()
        .filter(|p| p.split(':').next() == Some(collection))
        .collect();
    let (what, listed) = match collection {
        "service" => ("service package", "the service packages are"),
        "agent" => ("agent package", "the agent packages are"),
        _ => ("std package", "the std packages are"),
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
        "delete this import".to_owned()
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

/// The retired import paths of the package whose two parses are `int.from_str` and
/// `float.from_str` now: importing one is the [`strconv_gone`] error.
const GONE: [&str; 2] = ["std:strconv", "core:strconv"];

/// The name an import of a [`GONE`] path binds when it has no `as`.
pub(crate) const GONE_NAME: &str = "strconv";

/// Each call of the [`GONE`] package, with the std namespace whose `from_str` replaces it.
const GONE_CALLS: [(&str, &str); 2] = [("parse_int", "int"), ("parse_float", "float")];

/// Whether import path `path` is a [`GONE`] one.
pub(crate) fn gone(path: &str) -> bool {
    GONE.contains(&path)
}

/// The std namespace whose `from_str` replaces `member`, a call of the [`GONE`] package:
/// `int` for `parse_int`; `None` for any other member.
pub(crate) fn gone_call(member: &str) -> Option<&'static str> {
    GONE_CALLS
        .iter()
        .find(|(call, _)| *call == member)
        .map(|(_, ns)| *ns)
}

/// The error for `name.member` at `span`, a call of the [`GONE`] package read off `name`,
/// which `ns.from_str` replaces.
pub(crate) fn gone_call_error(span: Span, name: &str, member: &str, ns: &str) -> Diagnostic {
    Diagnostic::error(span, format!("{name}.{member} is {ns}.from_str now"))
        .hint(format!("write {ns}.from_str(…)"))
}

/// The error for an import of `path`, a [`GONE`] one, at `span`, whose hint writes the
/// imports of `uses`, the std namespaces whose `from_str` replaces a call the file reads off
/// it, or of either when it reads none.
pub(crate) fn strconv_gone(span: Span, path: &str, uses: &BTreeSet<&str>) -> Diagnostic {
    let imports: Vec<String> = GONE_CALLS
        .iter()
        .filter(|(_, ns)| uses.contains(ns))
        .map(|(_, ns)| format!("import \"std:{ns}\""))
        .collect();
    let hint = if imports.is_empty() {
        let either: Vec<String> = GONE_CALLS
            .iter()
            .map(|(_, ns)| format!("import \"std:{ns}\""))
            .collect();
        format!("write {}", either.join(" or "))
    } else {
        format!("write {}", imports.join("; "))
    };
    Diagnostic::error(span, format!("\"{path}\" is gone")).hint(hint)
}

/// Whether `name` is a std package's default name that is also a prelude word (§3.4,
/// §14.1): `int` and `float`, each the package that reads its type from text and the
/// prelude's conversion. A bare one is the prelude's; one a `.` follows is the package's.
pub(crate) fn shares_prelude_name(name: &str) -> bool {
    PACKAGES.iter().any(|p| p.binds == name) && crate::resolve::PRELUDE.contains(&name)
}

/// The `service` package a `core:<kind>` import path means: the package of service kind
/// `<kind>`, which is in the `service` collection; `None` for any other path.
pub(crate) fn moved_kind(path: &str) -> Option<&'static StdPackage> {
    path.strip_prefix("core:").and_then(of_kind)
}

/// The error at `span` for an import of `package`, a service kind's, by its path in `core`,
/// which the file binds as `alias` when it has one; its hint is the import to write in its
/// place.
pub(crate) fn kind_moved(span: Span, package: &StdPackage, alias: Option<&str>) -> Diagnostic {
    Diagnostic::error(span, kind_moved_message(package.binds))
        .hint(write_import(package.path, alias))
}

/// The message of [`kind_moved`] for service kind `kind`.
fn kind_moved_message(kind: &str) -> String {
    format!(
        "\"core:{kind}\" is not a core package: service kind {kind} is in the service collection"
    )
}

/// Whether `diagnostic` is the error for a service kind imported from `core`. The repo's
/// own files and examples must give none.
#[must_use]
pub fn imports_a_service_kind_from_core(diagnostic: &Diagnostic) -> bool {
    diagnostic.severity == Severity::Error
        && PACKAGES
            .iter()
            .filter_map(|p| p.kind)
            .any(|kind| diagnostic.message == kind_moved_message(kind))
}

/// The `agent` package a `vendor:<kind>` import path means: the package of agent kind
/// `<kind>` of `agents`; `None` for any other path.
pub(crate) fn moved_agent(path: &str, agents: &'static [AgentDecl]) -> Option<&'static AgentDecl> {
    path.strip_prefix("vendor:")
        .and_then(|kind| agent::find(agents, kind))
}

/// The error at `span` for an import of `decl`'s package by its path in the retired
/// `vendor` collection, which the file binds as `alias` when it has one; its hint is the
/// import to write in its place.
pub(crate) fn agent_moved(span: Span, decl: &AgentDecl, alias: Option<&str>) -> Diagnostic {
    Diagnostic::error(span, agent_moved_message(decl)).hint(write_import(&decl.path, alias))
}

/// The message of [`agent_moved`] for `decl`.
fn agent_moved_message(decl: &AgentDecl) -> String {
    format!("\"vendor:{}\" is \"{}\" now", decl.kind, decl.path)
}

/// Whether `diagnostic` is the error for a retired way of writing an agent: an import from
/// the `vendor` collection, a reply type after `->`, a conversation opened with
/// `session_open`, or an agent declared as `agent(kind) { … }`, `agents` declaring the agent
/// kinds. The repo's own files and examples must give none.
#[must_use]
pub fn writes_a_retired_agent_spelling(diagnostic: &Diagnostic, agents: &[AgentDecl]) -> bool {
    diagnostic.severity == Severity::Error
        && (agents
            .iter()
            .any(|decl| diagnostic.message == agent_moved_message(decl))
            || diagnostic.message == crate::parser::REPLY_ARROW
            || diagnostic
                .message
                .contains(&format!(".{} is now ", stdlib::SESSION_OPEN))
            || diagnostic
                .message
                .starts_with(&format!("{}: ", crate::check::RETIRED_AGENT_FORM)))
}

/// The `std` package a `core:<leaf>` import path means: the library package `std:<leaf>`;
/// `None` for any other path.
pub(crate) fn moved_std(path: &str) -> Option<&'static StdPackage> {
    let leaf = path.strip_prefix("core:")?;
    PACKAGES
        .iter()
        .find(|p| p.path.strip_prefix("std:") == Some(leaf))
}

/// The error at `span` for an import of `package`, a library package, by its path in `core`,
/// which the file binds as `alias` when it has one; its hint is the import to write in its
/// place.
pub(crate) fn std_moved(span: Span, package: &StdPackage, alias: Option<&str>) -> Diagnostic {
    Diagnostic::error(span, std_moved_message(package)).hint(write_import(package.path, alias))
}

/// The message of [`std_moved`] for `package`.
fn std_moved_message(package: &StdPackage) -> String {
    format!("\"core:{}\" is \"{}\" now", package.binds, package.path)
}

/// Whether `diagnostic` is the error for a library package imported from `core`. The repo's
/// own files and examples must give none.
#[must_use]
pub fn imports_the_library_from_core(diagnostic: &Diagnostic) -> bool {
    diagnostic.severity == Severity::Error
        && PACKAGES
            .iter()
            .filter(|p| p.path.starts_with("std:"))
            .any(|p| diagnostic.message == std_moved_message(p))
}

/// The `afkd` package a retired path of it means, `core` or `core:daemon`; `None` for any
/// other path.
pub(crate) fn moved_runtime(path: &str) -> Option<&'static StdPackage> {
    RETIRED_RUNTIME.contains(&path).then(|| known(RUNTIME))
}

/// The error at `span` for an import of the runtime's own package by `path`, a retired path
/// of it, which the file binds as `alias` when it has one; its hint is the import to write in
/// its place.
pub(crate) fn runtime_moved(span: Span, path: &str, alias: Option<&str>) -> Diagnostic {
    Diagnostic::error(span, runtime_moved_message(path)).hint(write_import(RUNTIME, alias))
}

/// The message of [`runtime_moved`] for retired path `path`.
fn runtime_moved_message(path: &str) -> String {
    format!("\"{path}\" is \"{RUNTIME}\" now")
}

/// Whether `diagnostic` is the error for a retired spelling of the runtime's own package: an
/// import of `core` or `core:daemon`, a `core.<Type>`, or a daemon call read off `daemon`. The
/// repo's own files and examples must give none.
#[must_use]
pub fn writes_core(diagnostic: &Diagnostic) -> bool {
    let message = diagnostic.message.as_str();
    diagnostic.severity == Severity::Error
        && (RETIRED_RUNTIME
            .iter()
            .any(|path| message == runtime_moved_message(path))
            || (message.starts_with("core.") && message.contains(" is now "))
            || message == "unknown name \"daemon\"")
}

/// The hint of a moved import: the import of `path`, written in its place with the file's
/// `alias` when it has one.
fn write_import(path: &str, alias: Option<&str>) -> String {
    match alias {
        Some(alias) => format!("write import \"{path}\" as {alias}"),
        None => format!("write import \"{path}\""),
    }
}

/// The name to suggest after `as` for std package `package`: `std_fs`, and
/// `claude_agent` for an agent kind.
pub(crate) fn alias_for(package: PackageRef) -> String {
    match package.agent() {
        Some(decl) => format!("{}_agent", decl.kind),
        None => format!("std_{}", package.binds()),
    }
}

/// What a message calls the std package a value target `ns` names: a std namespace when
/// code reads values off it, else a std package.
pub(crate) fn noun(ns: &str, agents: &'static [AgentDecl]) -> &'static str {
    match by_name(ns, agents) {
        Some(package) if !package.namespace() => "std package",
        _ => "std namespace",
    }
}

/// The error for the std package a value target `ns` names, which the file binds as
/// `name`, read as a value at `span`.
pub(crate) fn not_a_value(
    span: Span,
    ns: &str,
    name: &str,
    agents: &'static [AgentDecl],
) -> Diagnostic {
    let diagnostic = Diagnostic::error(span, format!("{} {name} is not a value", noun(ns, agents)));
    match by_name(ns, agents) {
        Some(package) if !package.namespace() => {
            diagnostic.hint(declares_only(package, name, agents))
        }
        _ => diagnostic.hint(format!("name one of its members, as in {name}.<name>")),
    }
}

/// The error for `member`, read at `at` (the whole read at `whole`), off the std package
/// a value target `ns` names, which the file binds as `name`, when it is a type of that
/// package or the package declares no values; `None` for any other member of a namespace,
/// whose members are its functions.
pub(crate) fn no_value(
    whole: Span,
    at: Span,
    ns: &str,
    name: &str,
    member: &str,
    agents: &'static [AgentDecl],
) -> Option<Diagnostic> {
    let package = by_name(ns, agents)?;
    if package.types().contains(&member) {
        return Some(
            Diagnostic::error(whole, format!("{name}.{member} is a type, not a value")).hint(
                format!("write it where a type goes, as in p: {name}.{member}"),
            ),
        );
    }
    if package.namespace() {
        return None;
    }
    let hint = match nearest(member, &stdlib::members(ns, agents)) {
        Some(near) => format!("did you mean \"{name}.{near}\"?"),
        None => declares_only(package, name, agents),
    };
    Some(Diagnostic::error(at, format!("std package {name} has no value \"{member}\"")).hint(hint))
}

/// What `package`, which declares no values and which the file binds as `name`, declares
/// instead: `webhook declares only service kind webhook and type webhook.Request`, or for an
/// agent package its kind, its types and its procs.
fn declares_only(package: PackageRef, name: &str, agents: &'static [AgentDecl]) -> String {
    // A package with a name binds it to its one kind.
    let kinds = if package.agent().is_some() {
        Some(format!("agent kind {name}"))
    } else {
        package.kind().map(|_| format!("service kind {name}"))
    };
    let types = match package.types().as_slice() {
        [] => None,
        [only] => Some(format!("type {name}.{only}")),
        [first, ..] => Some(format!("types, such as {name}.{first}")),
    };
    let procs: Vec<String> = stdlib::members(package.binds(), agents)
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdBindings {
    /// The agent kinds the load declares, each with its `agent` package.
    agents: &'static [AgentDecl],
    /// Each name a std import binds, with that package's path and the span of the name:
    /// the `as` name, or the path.
    bound: BTreeMap<String, (&'static str, Span)>,
    /// The path of every std package the file imports, whatever name it is under.
    imported: BTreeSet<&'static str>,
    /// Whether the file imports the retired `core:schedule`.
    retired: bool,
    /// Each name an import of a [`GONE`] path binds, which names nothing.
    gone: BTreeSet<String>,
}

impl StdBindings {
    /// A file's std imports, none yet, of a load that declares agent kinds `agents`.
    #[must_use]
    pub fn new(agents: &'static [AgentDecl]) -> Self {
        Self {
            agents,
            bound: BTreeMap::new(),
            imported: BTreeSet::new(),
            retired: false,
            gone: BTreeSet::new(),
        }
    }

    /// The agent kinds the load declares.
    pub(crate) fn agents(&self) -> &'static [AgentDecl] {
        self.agents
    }

    /// Records that the file imports `path`.
    pub(crate) fn import(&mut self, path: &'static str) {
        self.imported.insert(path);
    }

    /// Records that the file imports the retired `core:schedule`.
    pub(crate) fn import_retired(&mut self) {
        self.retired = true;
    }

    /// Binds `name` to an import of a [`GONE`] path, whose error covers each read off it.
    pub(crate) fn bind_gone(&mut self, name: &str) {
        self.gone.insert(name.to_owned());
    }

    /// Whether `name` is bound to an import of a [`GONE`] path.
    pub(crate) fn is_gone(&self, name: &str) -> bool {
        self.gone.contains(name)
    }

    /// Binds `name`, at `span`, to the std package at `path`.
    pub(crate) fn bind(&mut self, name: &str, path: &'static str, span: Span) {
        self.bound.insert(name.to_owned(), (path, span));
    }

    /// Whether the file imports the std package at `path`, under any name.
    #[must_use]
    pub fn imports(&self, path: &str) -> bool {
        self.imported.contains(path)
    }

    /// The std package `name` is bound to in the file.
    #[must_use]
    pub fn bound(&self, name: &str) -> Option<PackageRef> {
        self.bound
            .get(name)
            .and_then(|(path, _)| package(path, self.agents))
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
    fn name_of(&self, package: PackageRef) -> &str {
        self.bound
            .iter()
            .find(|(_, (path, _))| *path == package.path())
            .map_or(package.binds(), |(name, _)| name.as_str())
    }

    /// The std namespace `name` names in the file, by its default name (`fs` for
    /// `std_fs`), after the file's own names, packages and plugins: a std import bound
    /// to it, or a namespace whose package the file does not import under any name,
    /// which is [`StdFix`]. A name the prelude shares, `int` or `float`,
    /// is the prelude's here; read before a `.`, it is
    /// [`namespace_target`](Self::namespace_target)'s.
    pub(crate) fn value_target(&self, name: &str) -> Option<(&'static str, Option<StdFix>)> {
        if shares_prelude_name(name) {
            return None;
        }
        self.namespace_target(name)
    }

    /// The std namespace `name` names in the file when a `.` follows it, as
    /// [`value_target`](Self::value_target) but for a name the prelude shares, which is the
    /// package here: `int` in `int.from_str(s)`.
    pub(crate) fn namespace_target(&self, name: &str) -> Option<(&'static str, Option<StdFix>)> {
        if let Some(package) = self.bound(name) {
            return Some((package.binds(), None));
        }
        let package =
            by_name(name, self.agents).filter(|p| p.namespace() && !self.imports(p.path()))?;
        let fix = StdFix::Import {
            path: package.path(),
            what: name.to_owned(),
        };
        Some((package.binds(), Some(fix)))
    }

    /// The names code may read a std namespace by in the file, for a did-you-mean: its
    /// bound ones, and the unimported namespaces, each with the path of the import it
    /// needs. An unimported name the prelude shares, `int` or `float`, is left to the
    /// prelude's, which a bare word means and which needs no import.
    pub(crate) fn value_names(&self) -> Vec<(&str, Option<&'static str>)> {
        let mut names: Vec<(&str, Option<&'static str>)> =
            self.names().map(|name| (name, None)).collect();
        let unimported = PACKAGES
            .iter()
            .filter(|p| p.namespace && !shares_prelude_name(p.binds));
        for package in unimported {
            if !self.imports(package.path) && names.iter().all(|(n, _)| *n != package.binds) {
                names.push((package.binds, Some(package.path)));
            }
        }
        names
    }

    /// The compiled-in service kind `service(name)` names in the file, and its fix when the
    /// file does not import it; `plugin` when the file imports a plugin as `name`, which
    /// wins. Beside `core:schedule`, the schedule kinds resolve as imported.
    pub(crate) fn service_kind(
        &self,
        name: &str,
        plugin: bool,
    ) -> Option<(&'static str, Option<StdFix>)> {
        if let Some(package) = self.bound(name) {
            return package.kind().map(|kind| (kind, None));
        }
        let package = of_kind(name)?;
        let kind = package.kind?;
        if self.retired && self.retired_kind(name).is_some() {
            Some((kind, None))
        } else if !plugin && !self.imports(package.path) {
            let fix = StdFix::Import {
                path: package.path,
                what: format!("service kind {name}"),
            };
            Some((kind, Some(fix)))
        } else {
            None
        }
    }

    /// The declared agent kind `agent(name)` names in the file, and its fix when the file
    /// does not import it: an `agent` import bound to `name`, or the kind of that default
    /// name when the file imports its package under no name and imports no plugin as `name`
    /// (`plugin`), which wins over it.
    pub(crate) fn agent_kind(
        &self,
        name: &str,
        plugin: bool,
    ) -> Option<(&'static AgentDecl, Option<StdFix>)> {
        if let Some(package) = self.bound(name) {
            return package.agent().map(|decl| (decl, None));
        }
        let decl = agent::find(self.agents, name).filter(|d| !plugin && !self.imports(&d.path))?;
        let fix = StdFix::Import {
            path: &decl.path,
            what: format!("agent kind {name}"),
        };
        Some((decl, Some(fix)))
    }

    /// The import path and bound name of the std package providing service or agent
    /// kind `kind`, when the file imports it under another name: `service(webhook)`
    /// beside `import "service:webhook" as hook`, `claude.agent(…)` beside
    /// `import "agent:claude" as claude_agent`.
    pub(crate) fn renamed_kind(&self, kind: &str) -> Option<(&'static str, &str)> {
        let package = of_kind(kind)
            .map(PackageRef::Std)
            .or_else(|| agent::find(self.agents, kind).map(PackageRef::Agent))
            .filter(|p| self.imports(p.path()))?;
        let bound = self.name_of(package);
        (bound != kind).then_some((package.path(), bound))
    }

    /// The import path and bound name of the std package whose import binds `name` by
    /// default, when the file imports it under another name: `fs` beside
    /// `import "std:fs" as std_fs`.
    pub(crate) fn imported_as(&self, name: &str) -> Option<(&'static str, &str)> {
        let package = by_name(name, self.agents).filter(|p| self.imports(p.path()))?;
        let bound = self.name_of(package);
        (bound != name).then_some((package.path(), bound))
    }

    /// The name the file reads std namespace `ns` by: its bound name, else `ns`.
    pub(crate) fn namespace_name<'s>(&'s self, ns: &'s str) -> &'s str {
        by_name(ns, self.agents).map_or(ns, |package| self.name_of(package))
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

    /// The std type `segments` name in the file, once they are known to name no struct,
    /// enum, package or plugin of the file's: a type of a std import bound to the first
    /// segment, of a std package the file does not import ([`StdFix`]), or an old
    /// spelling ([`StdFix`]); else the hint for an unknown one, or [`StdType::NotStd`].
    pub(crate) fn std_type(&self, segments: &[&str]) -> StdType {
        match segments {
            [name, ty] => {
                if let Some(package) = self.bound(name) {
                    return type_in(package, name, ty, None);
                }
                if *name == RETIRED_RUNTIME[0] {
                    return self.core_type(ty);
                }
                match by_name(name, self.agents).filter(|p| !self.imports(p.path())) {
                    Some(package) => {
                        let fix = StdFix::Import {
                            path: package.path(),
                            what: name.to_string(),
                        };
                        type_in(package, name, ty, Some(fix))
                    }
                    None => StdType::NotStd,
                }
            }
            ["Process_Result"] => self.renamed("Process_Result", RUNTIME, "Process_Result"),
            _ => StdType::NotStd,
        }
    }

    /// `core.<ty>`, the retired spelling of an `afkd` type; [`StdType::NotStd`] for any
    /// other `ty`.
    fn core_type(&self, ty: &str) -> StdType {
        if Type::afkd(ty).is_none() {
            return StdType::NotStd;
        }
        self.renamed(&format!("{}.{ty}", RETIRED_RUNTIME[0]), RUNTIME, ty)
    }

    /// `old`, now type `ty` of the package at `path`, one of [`PACKAGES`].
    fn renamed(&self, old: &str, path: &str, ty: &str) -> StdType {
        let package = PackageRef::Std(known(path));
        let found = type_of(package, ty).expect("a renamed type is a type of its package");
        let fix = StdFix::Rename {
            old: old.to_owned(),
            new: format!("{}.{ty}", self.name_of(package)),
            path: package.path(),
            add_import: !self.imports(package.path()),
        };
        StdType::Found(found, Some(fix))
    }
}

/// Type `ty` of `package`, which the file names `name`, with `fix` when it has one;
/// `afkd.Result` is the error that writes a `Result[T, E]` (§2.9).
fn type_in(package: PackageRef, name: &str, ty: &str, fix: Option<StdFix>) -> StdType {
    if package.path() == RUNTIME && ty == "Result" {
        return StdType::Unknown("write Result[T, E], as in Result[str, fs.Error]".to_owned());
    }
    match type_of(package, ty) {
        Some(found) => StdType::Found(found, fix),
        None => StdType::Unknown(types_hint(package, name, ty)),
    }
}

/// The checked type of `package`'s type `ty`.
fn type_of(package: PackageRef, ty: &str) -> Option<Type> {
    if !package.types().contains(&ty) {
        return None;
    }
    let package = match package {
        PackageRef::Std(package) => package,
        PackageRef::Agent(decl) => {
            return match ty {
                "Agent" => Some(Type::agent(AgentKind::Declared(decl))),
                "Session" => Some(Type::session(AgentKind::Declared(decl))),
                "Error" => Some(Type::Error(ErrorOf::Std(&decl.kind))),
                EFFORT_TYPE => Type::effort(decl),
                _ => None,
            };
        }
    };
    match package.path {
        RUNTIME => Type::afkd(ty),
        "service:webhook" => Some(Type::WebhookRequest),
        "std:time" if ty == "Time" => Some(Type::Time),
        "std:http" if ty == "Response" => Some(Type::HttpResponse),
        "std:fs" if ty == "Stat" => Some(Type::FsStat),
        // git, int, float, json, re and csv, whose one type is their error, and
        // fs's, time's and http's error.
        _ => Some(Type::Error(ErrorOf::Std(package.binds))),
    }
}

/// The hint for `name.ty`, no type of `package`, which the file names `name`.
fn types_hint(package: PackageRef, name: &str, ty: &str) -> String {
    match package.types().as_slice() {
        [] => format!("{} declares no types", package.path()),
        [only] => format!("{name}'s only type is {name}.{only}"),
        types => {
            if let Some(near) = nearest(ty, types) {
                format!("did you mean \"{name}.{near}\"?")
            } else {
                let all: Vec<String> = types.iter().map(|t| format!("{name}.{t}")).collect();
                format!("the {} types are {}", package.path(), all.join(", "))
            }
        }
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
            Self::Import { path, .. } => StdFixKey::Import(path),
            Self::Rename { old, .. } => StdFixKey::Rename(old.clone()),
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
/// for: of the runtime's own package `afkd` or of any collection, `std`, `service` or
/// `agent`.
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
#[must_use]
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
    use crate::types::{AgentKind, AFKD_TYPES};

    /// claude and codex, the kinds these tests' loads declare.
    fn agents() -> &'static [AgentDecl] {
        agent::fixture()
    }

    /// The std package at `path`, which the collection is known to have.
    fn pkg(path: &str) -> PackageRef {
        package(path, agents()).unwrap_or_else(|| panic!("the collection has {path}"))
    }

    fn bindings(imports: &[(&'static str, &str)]) -> StdBindings {
        let mut std = StdBindings::new(agents());
        for (path, name) in imports {
            std.import(path);
            if !name.is_empty() {
                std.bind(name, path, Span::default());
            }
        }
        std
    }

    #[test]
    fn the_collection_holds_every_std_package() {
        assert_eq!(
            paths(agents()),
            [
                "afkd",
                "std:fs",
                "std:git",
                "std:env",
                "std:time",
                "std:int",
                "std:float",
                "std:bool",
                "std:json",
                "std:io",
                "std:os",
                "std:re",
                "std:math",
                "std:csv",
                "std:http",
                "std:path",
                "std:str",
                "std:rnd",
                "std:fn",
                "service:interval",
                "service:daily",
                "service:hourly",
                "service:monthly",
                "service:manual",
                "service:fswatch",
                "service:webhook",
                "agent:claude",
                "agent:codex"
            ]
        );
        assert_eq!(
            std_names(agents()),
            [
                "afkd", "fs", "git", "env", "time", "int", "float", "bool", "json", "io", "os",
                "re", "math", "csv", "http", "path", "str", "rnd", "fn", "interval", "daily",
                "hourly", "monthly", "manual", "fswatch", "webhook", "claude", "codex"
            ]
        );
        let kinds: Vec<&str> = all(agents())
            .filter_map(PackageRef::agent)
            .map(|d| d.kind.as_str())
            .collect();
        let paths: Vec<&str> = all(agents())
            .filter_map(PackageRef::agent)
            .map(|d| d.path.as_str())
            .collect();
        assert_eq!(
            (kinds, paths),
            (vec!["claude", "codex"], vec!["agent:claude", "agent:codex"]),
            "every declared agent kind has one agent package, last"
        );
        assert!(
            all(&[]).all(|p| p.agent().is_none()),
            "a load that declares no agent kind has no agent package"
        );
        let kinds: Vec<&str> = PACKAGES.iter().filter_map(|p| p.kind).collect();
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
                (package.kind, package.namespace),
                (Some(package.binds), false),
                "{path} is service:fswatch's shape"
            );
        }
        assert_eq!(
            package(SCHEDULE, agents()),
            None,
            "the retired path names no package"
        );
        for package in all(agents()) {
            let collection = package.path().split(':').next();
            assert_eq!(
                package.kind().is_some(),
                collection == Some("service"),
                "{} is a service package exactly when it provides a service kind",
                package.path()
            );
            assert_eq!(
                package.agent().is_some(),
                collection == Some("agent"),
                "{} is an agent package exactly when it provides an agent kind",
                package.path()
            );
        }
        for package in all(agents()) {
            for ty in package.types() {
                assert!(type_of(package, ty).is_some(), "{}.{ty}", package.path());
            }
        }
        assert_eq!(PACKAGES[0].types, AFKD_TYPES);
        for retired in RETIRED_RUNTIME {
            assert_eq!(
                package(retired, agents()),
                None,
                "{retired} names no package"
            );
        }
        assert_eq!(
            type_of(pkg("service:webhook"), "Request").map(|t| t.to_string()),
            Some("webhook.Request".into())
        );
        assert_eq!(
            type_of(pkg(RUNTIME), "Daemon_Error").map(|t| t.to_string()),
            Some("afkd.Daemon_Error".into())
        );
        assert_eq!(
            type_of(pkg(RUNTIME), "Error").map(|t| t.to_string()),
            Some("afkd.Error".into())
        );
        assert_eq!(
            type_of(pkg("std:time"), "Time").map(|t| t.to_string()),
            Some("time.Time".into())
        );
        assert_eq!(
            type_of(pkg("std:time"), "Error").map(|t| t.to_string()),
            Some("time.Error".into())
        );
        for (path, ty, shown) in [
            ("agent:claude", "Agent", "claude.Agent"),
            ("agent:claude", "Session", "claude.Session"),
            ("agent:codex", "Error", "codex.Error"),
        ] {
            assert_eq!(
                type_of(pkg(path), ty).map(|t| t.to_string()),
                Some(shown.into())
            );
        }
        // A call's reply is its result's value, so no agent package has a reply type.
        assert_eq!(type_of(pkg("agent:claude"), "Reply"), None);
        assert_eq!(type_of(pkg("agent:codex"), "Reply"), None);
    }

    #[test]
    fn a_path_names_a_package_or_says_why_not() {
        assert!(is_std_path("afkd") && is_std_path("core") && is_std_path("agent:claude"));
        assert!(!is_std_path("lib/core") && !is_std_path("lib/afkd") && !is_std_path("daemon"));
        assert_eq!(
            find("afkd", Span::default(), agents()).unwrap().binds(),
            "afkd"
        );
        assert_eq!(
            find("std:git", Span::default(), agents()).unwrap().binds(),
            "git"
        );
        let near = find("std:gti", Span::default(), agents()).unwrap_err();
        assert_eq!(near.message, "unknown std package \"std:gti\"");
        assert_eq!(near.labels[0].message, "did you mean import \"std:git\"?");
        assert_eq!(
            near.labels[1].message,
            "the std packages are std:fs, std:git, std:env, std:time, std:int, std:float, \
             std:bool, std:json, std:io, std:os, std:re, std:math, std:csv, std:http, std:path, \
             std:str, std:rnd, std:fn"
        );
        // Hashing is `str`'s and `fs`'s, so `std:hash` is a path like any other unknown one.
        let hash = find("std:hash", Span::default(), agents()).unwrap_err();
        assert_eq!(hash.message, "unknown std package \"std:hash\"");
        assert_eq!(hash.labels[0].message, "did you mean import \"std:math\"?");
        assert!(
            !hash.labels[1].message.contains("std:hash"),
            "{}",
            hash.labels[1].message
        );
        assert_eq!(
            find("agent:codex", Span::default(), agents())
                .unwrap()
                .agent()
                .map(|d| d.kind.as_str()),
            Some("codex")
        );
        let gemini = find("agent:gemini", Span::default(), agents()).unwrap_err();
        assert_eq!(gemini.message, "unknown agent package \"agent:gemini\"");
        assert_eq!(
            gemini.labels[1].message,
            "the agent packages are agent:claude, agent:codex"
        );
        let near = find("agent:claud", Span::default(), agents()).unwrap_err();
        assert_eq!(
            near.labels[0].message,
            "did you mean import \"agent:claude\"?"
        );
        let core = find("core:daemn", Span::default(), agents()).unwrap_err();
        assert_eq!(core.message, "unknown collection \"core\"");
        let fs = find("std:filesystem", Span::default(), agents()).unwrap_err();
        assert_eq!(
            fs.labels[0].message,
            "import one of the packages the note lists"
        );
        let near = find("service:dialy", Span::default(), agents()).unwrap_err();
        assert_eq!(near.message, "unknown service package \"service:dialy\"");
        assert_eq!(
            near.labels[0].message,
            "did you mean import \"service:daily\"?"
        );
        assert_eq!(
            near.labels[1].message,
            "the service packages are service:interval, service:daily, service:hourly, \
             service:monthly, service:manual, service:fswatch, service:webhook"
        );
        let cron = find("service:cron", Span::default(), agents()).unwrap_err();
        assert_eq!(
            cron.labels[0].message,
            "import one of the packages the note lists"
        );
        let acme = find("acme:x", Span::default(), agents()).unwrap_err();
        assert_eq!(acme.message, "unknown collection \"acme\"");
        assert_eq!(
            acme.labels[0].message,
            "the library comes from std, as in import \"std:fs\", service kinds from service, \
             as in import \"service:daily\", and agent kinds from agent, as in import \
             \"agent:claude\"; the runtime's own package is import \"afkd\""
        );
        assert_eq!(core.labels[0].message, acme.labels[0].message);
        assert_eq!(alias_for(pkg("agent:claude")), "claude_agent");
        assert_eq!(alias_for(pkg("std:fs")), "std_fs");
        assert_eq!(alias_for(pkg("service:daily")), "std_daily");
    }

    #[test]
    fn a_service_kind_imported_from_core_means_its_service_package() {
        for kind in [
            "interval", "daily", "hourly", "monthly", "manual", "fswatch", "webhook",
        ] {
            let package = moved_kind(&format!("core:{kind}")).unwrap();
            assert_eq!(package.path, format!("service:{kind}"));
            let error = kind_moved(Span::default(), package, None);
            assert_eq!(
                error.message,
                format!(
                    "\"core:{kind}\" is not a core package: service kind {kind} is in the \
                     service collection"
                )
            );
            assert_eq!(
                error.labels[0].message,
                format!("write import \"service:{kind}\"")
            );
            assert!(imports_a_service_kind_from_core(&error));
            assert!(!needs_std_import(&error));
        }
        for path in [
            "core:fs",
            "std:fs",
            "core:schedule",
            "core:io",
            "service:daily",
            "daily",
            "core:",
        ] {
            assert_eq!(moved_kind(path), None, "{path} is no moved kind");
        }
        let aliased = kind_moved(Span::default(), known("service:daily"), Some("clock"));
        assert_eq!(
            aliased.labels[0].message,
            "write import \"service:daily\" as clock"
        );
        let unknown = find("core:dialy", Span::default(), agents()).unwrap_err();
        assert!(!imports_a_service_kind_from_core(&unknown));
    }

    #[test]
    fn a_library_package_imported_from_core_means_its_std_package() {
        for leaf in [
            "fs", "git", "env", "time", "int", "float", "bool", "json", "io", "os", "re", "math",
            "csv", "http", "path", "str", "rnd", "fn",
        ] {
            let package = moved_std(&format!("core:{leaf}")).unwrap();
            assert_eq!(package.path, format!("std:{leaf}"));
            assert_eq!(package.binds, leaf);
            let error = std_moved(Span::default(), package, None);
            assert_eq!(
                error.message,
                format!("\"core:{leaf}\" is \"std:{leaf}\" now")
            );
            assert_eq!(
                error.labels[0].message,
                format!("write import \"std:{leaf}\"")
            );
            let aliased = std_moved(Span::default(), package, Some("files"));
            assert_eq!(
                aliased.labels[0].message,
                format!("write import \"std:{leaf}\" as files")
            );
            assert!(imports_the_library_from_core(&error));
            assert!(!imports_a_service_kind_from_core(&error));
            assert!(!writes_a_retired_agent_spelling(&error, agents()));
            assert!(!needs_std_import(&error));
            // The constructor is named apart, so the catalogue's count of sites passes over it.
            let error = Diagnostic::error;
            let mut warning = error(Span::default(), std_moved_message(package));
            warning.severity = Severity::Warning;
            assert!(!imports_the_library_from_core(&warning), "{leaf}");
        }
        for path in [
            "core",
            "core:daemon",
            "core:daily",
            "core:schedule",
            "std:fs",
            "core:",
            "fs",
            "core:hash",
        ] {
            assert_eq!(moved_std(path), None, "{path} is no moved library package");
        }
        let kind = kind_moved(Span::default(), known("service:daily"), None);
        assert!(!imports_the_library_from_core(&kind));
        let unknown = find("std:gti", Span::default(), agents()).unwrap_err();
        assert!(!imports_the_library_from_core(&unknown));
    }

    #[test]
    fn core_and_core_daemon_are_afkd_now() {
        for path in ["core", "core:daemon"] {
            assert_eq!(moved_runtime(path), Some(known(RUNTIME)), "{path}");
            let error = runtime_moved(Span::default(), path, None);
            assert_eq!(error.message, format!("\"{path}\" is \"afkd\" now"));
            assert_eq!(error.labels[0].message, "write import \"afkd\"");
            let aliased = runtime_moved(Span::default(), path, Some("rt"));
            assert_eq!(aliased.labels[0].message, "write import \"afkd\" as rt");
            assert!(writes_core(&error), "{path}");
            assert!(!imports_the_library_from_core(&error));
            assert!(!needs_std_import(&error));
            let mut warning = error;
            warning.severity = Severity::Warning;
            assert!(!writes_core(&warning), "{path}");
        }
        for path in [
            "core:fs",
            "afkd",
            "core:",
            "daemon",
            "core:daily",
            "lib/core",
        ] {
            assert_eq!(
                moved_runtime(path),
                None,
                "{path} is no retired path of afkd"
            );
        }
        // The constructor is named apart, so the catalogue's count of sites passes over it.
        let error = Diagnostic::error;
        for (message, retired) in [
            ("core.Run is now afkd.Run", true),
            ("core.Process_Error is now afkd.Process_Error", true),
            ("unknown name \"daemon\"", true),
            ("\"core:fs\" is \"std:fs\" now", false),
            ("unknown name \"fs\"", false),
            ("Process_Result is now afkd.Process_Result", false),
            ("unknown type \"core.Agent\"", false),
        ] {
            assert_eq!(
                writes_core(&error(Span::default(), message)),
                retired,
                "{message}"
            );
        }
    }

    #[test]
    fn an_agent_kind_imported_from_vendor_means_its_agent_package() {
        for kind in ["claude", "codex"] {
            let package = moved_agent(&format!("vendor:{kind}"), agents()).unwrap();
            assert_eq!(package.path, format!("agent:{kind}"));
            let error = agent_moved(Span::default(), package, None);
            assert_eq!(
                error.message,
                format!("\"vendor:{kind}\" is \"agent:{kind}\" now")
            );
            assert_eq!(
                error.labels[0].message,
                format!("write import \"agent:{kind}\"")
            );
            assert!(writes_a_retired_agent_spelling(&error, agents()));
            assert!(!imports_a_service_kind_from_core(&error));
            assert!(!needs_std_import(&error));
        }
        for path in [
            "vendor:gemini",
            "agent:claude",
            "core:claude",
            "vendor:",
            "claude",
        ] {
            assert_eq!(
                moved_agent(path, agents()),
                None,
                "{path} is no moved agent kind"
            );
        }
        let codex = agent::find(agents(), "codex").unwrap();
        let aliased = agent_moved(Span::default(), codex, Some("cx"));
        assert_eq!(
            aliased.labels[0].message,
            "write import \"agent:codex\" as cx"
        );
        // The collection is gone: a path in it that names no kind is an unknown collection.
        let gemini = find("vendor:gemini", Span::default(), agents()).unwrap_err();
        assert_eq!(gemini.message, "unknown collection \"vendor\"");
        // The other retired spellings the predicate reads, and none of their neighbours. The
        // constructor is named apart, so the catalogue's count of sites passes over it.
        let error = Diagnostic::error;
        for (message, retired) in [
            (crate::parser::REPLY_ARROW, true),
            ("claude.session_open is now claude.session", true),
            ("cx.session_open is now cx.session", true),
            ("an agent is made by a call: claude.agent(…)", true),
            ("an agent is made by a call: kanban.fast_agent(…)", true),
            ("fs.read is now fs.read_file", false),
            ("unknown agent package \"agent:gemini\"", false),
        ] {
            let diagnostic = error(Span::default(), message);
            assert_eq!(
                writes_a_retired_agent_spelling(&diagnostic, agents()),
                retired,
                "{message}"
            );
            let mut warning = diagnostic;
            warning.severity = Severity::Warning;
            assert!(
                !writes_a_retired_agent_spelling(&warning, agents()),
                "{message}"
            );
        }
    }

    #[test]
    fn agent_kinds_resolve_through_their_agent_import_or_need_it() {
        let none = bindings(&[]);
        let (kind, fix) = none.agent_kind("claude", false).unwrap();
        assert_eq!(kind.kind, "claude");
        assert_eq!(
            fix.unwrap(),
            StdFix::Import {
                path: "agent:claude",
                what: "agent kind claude".into()
            }
        );
        assert_eq!(none.agent_kind("claude", true), None, "a plugin wins");
        assert_eq!(none.agent_kind("gemini", false), None);
        assert_eq!(none.agent_kind("fs", false), None, "fs is no agent kind");

        let aliased = bindings(&[("agent:claude", "claude_agent"), ("agent:codex", "codex")]);
        let kind = |name, plugin| {
            aliased
                .agent_kind(name, plugin)
                .map(|(d, fix)| (d.kind.as_str(), fix))
        };
        assert_eq!(kind("claude_agent", false), Some(("claude", None)));
        assert_eq!(kind("codex", true), Some(("codex", None)));
        assert_eq!(
            aliased.agent_kind("claude", false),
            None,
            "imported under another name"
        );
        assert_eq!(
            aliased.renamed_kind("claude"),
            Some(("agent:claude", "claude_agent"))
        );
        assert_eq!(aliased.renamed_kind("codex"), None);
        let session = Type::session(AgentKind::Declared(
            agent::find(agents(), "claude").unwrap(),
        ));
        assert_eq!(
            aliased.std_type(&["claude_agent", "Session"]),
            StdType::Found(session, None)
        );
        assert_eq!(
            aliased.std_type(&["claude_agent", "Reply"]),
            StdType::Unknown(
                "the agent:claude types are claude_agent.Agent, claude_agent.Session, \
                 claude_agent.Error, claude_agent.Effort"
                    .into()
            )
        );
        assert!(matches!(
            none.std_type(&["claude", "Session"]),
            StdType::Found(
                _,
                Some(StdFix::Import {
                    path: "agent:claude",
                    ..
                })
            )
        ));
    }

    #[test]
    fn names_resolve_through_their_import_or_need_it() {
        let none = bindings(&[]);
        let (ns, fix) = none.value_target("fs").unwrap();
        assert_eq!(ns, "fs");
        assert_eq!(fix.unwrap().key(), StdFixKey::Import("std:fs"));
        assert_eq!(none.value_target("core"), None, "core names no package");
        assert_eq!(none.value_target("daemon"), None, "daemon names no package");
        let (ns, fix) = none.value_target("afkd").unwrap();
        assert_eq!(ns, "afkd");
        assert_eq!(fix.unwrap().key(), StdFixKey::Import("afkd"));
        let runtime = bindings(&[("afkd", "rt")]);
        assert_eq!(runtime.value_target("rt"), Some(("afkd", None)));
        assert_eq!(runtime.namespace_name("afkd"), "rt");
        assert_eq!(none.value_target("webhook"), None);

        let aliased = bindings(&[("std:fs", "std_fs")]);
        assert_eq!(aliased.value_target("std_fs"), Some(("fs", None)));
        assert_eq!(
            aliased.value_target("fs"),
            None,
            "imported under another name"
        );
        let names = aliased.value_names();
        assert!(names.contains(&("std_fs", None)), "{names:?}");
        assert!(names.contains(&("git", Some("std:git"))), "{names:?}");
        assert!(
            names.iter().all(|(name, _)| !shares_prelude_name(name)),
            "a bare int or float is the prelude's: {names:?}"
        );

        let kinds = bindings(&[
            ("service:daily", "daily"),
            ("service:interval", "every"),
            ("service:webhook", "hook"),
        ]);
        assert_eq!(kinds.service_kind("daily", false), Some(("daily", None)));
        assert_eq!(kinds.service_kind("every", false), Some(("interval", None)));
        assert_eq!(kinds.service_kind("hook", false), Some(("webhook", None)));
        assert_eq!(kinds.service_kind("webhook", false), None);
        assert_eq!(kinds.service_kind("interval", false), None);
        assert!(matches!(
            none.service_kind("fswatch", false),
            Some(("fswatch", Some(_)))
        ));
        assert!(matches!(
            none.service_kind("hourly", false),
            Some((
                "hourly",
                Some(StdFix::Import {
                    path: "service:hourly",
                    ..
                })
            ))
        ));
        assert_eq!(none.service_kind("nightly", false), None);
        assert!(none
            .service_kind("fswatch", false)
            .is_some_and(|(_, s)| s.is_some()));
        assert_eq!(none.service_kind("fswatch", true), None, "a plugin wins");
        assert_eq!(none.service_kind("daily", true), None, "a plugin wins");
        assert_eq!(kinds.service_kind("daily", true), Some(("daily", None)));
        assert_eq!(
            kinds.renamed_kind("webhook"),
            Some(("service:webhook", "hook"))
        );
        assert_eq!(
            kinds.renamed_kind("interval"),
            Some(("service:interval", "every"))
        );
        assert_eq!(kinds.renamed_kind("daily"), None);
    }

    #[test]
    fn int_and_float_are_the_prelude_bare_and_their_packages_before_a_dot() {
        let none = bindings(&[]);
        for name in ["int", "float"] {
            assert!(shares_prelude_name(name), "{name}");
            assert_eq!(
                none.value_target(name),
                None,
                "a bare {name} is the prelude's"
            );
            let (ns, fix) = none.namespace_target(name).unwrap();
            assert_eq!(ns, name);
            assert_eq!(
                fix.unwrap().key(),
                StdFixKey::Import(known(&format!("std:{name}")).path)
            );
        }
        for name in ["fs", "str", "len", "sort", "strconv"] {
            assert!(!shares_prelude_name(name), "{name}");
        }
        let imported = bindings(&[("std:int", "int"), ("std:float", "real")]);
        assert_eq!(imported.value_target("int"), None);
        assert_eq!(imported.namespace_target("int"), Some(("int", None)));
        assert_eq!(imported.value_target("real"), Some(("float", None)));
        assert_eq!(imported.namespace_target("real"), Some(("float", None)));
        assert_eq!(
            imported.namespace_target("float"),
            None,
            "imported under another name"
        );
        assert_eq!(imported.imported_as("float"), Some(("std:float", "real")));
        assert_eq!(
            imported.std_type(&["int", "Error"]),
            StdType::Found(Type::Error(ErrorOf::Std("int")), None)
        );
        assert_eq!(
            imported.std_type(&["real", "Error"]),
            StdType::Found(Type::Error(ErrorOf::Std("float")), None)
        );
    }

    #[test]
    fn bool_is_the_type_bare_in_a_type_and_its_package_before_a_dot() {
        assert!(!shares_prelude_name("bool"), "bool is no prelude word");
        let none = bindings(&[]);
        for (ns, fix) in [
            none.value_target("bool").unwrap(),
            none.namespace_target("bool").unwrap(),
        ] {
            assert_eq!(ns, "bool");
            assert_eq!(fix.unwrap().key(), StdFixKey::Import("std:bool"));
        }
        let imported = bindings(&[("std:bool", "bool")]);
        assert_eq!(imported.value_target("bool"), Some(("bool", None)));
        assert_eq!(imported.namespace_target("bool"), Some(("bool", None)));
        assert_eq!(
            imported.std_type(&["bool", "Error"]),
            StdType::Found(Type::Error(ErrorOf::Std("bool")), None)
        );
        let aliased = bindings(&[("std:bool", "flag")]);
        assert_eq!(aliased.value_target("flag"), Some(("bool", None)));
        assert_eq!(aliased.namespace_target("flag"), Some(("bool", None)));
        assert_eq!(
            aliased.value_target("bool"),
            None,
            "imported under another name"
        );
        assert_eq!(aliased.imported_as("bool"), Some(("std:bool", "flag")));
        assert_eq!(
            aliased.std_type(&["flag", "Error"]),
            StdType::Found(Type::Error(ErrorOf::Std("bool")), None)
        );
    }

    #[test]
    fn strconv_is_gone_and_its_calls_are_from_str() {
        for path in ["std:strconv", "core:strconv"] {
            assert!(gone(path), "{path}");
            assert_eq!(package(path, agents()), None, "{path} names no package");
            assert_eq!(moved_std(path), None, "{path} is gone, not moved");
        }
        assert!(!gone("std:int") && !gone("strconv") && !gone("core:int"));
        assert_eq!(gone_call("parse_int"), Some("int"));
        assert_eq!(gone_call("parse_float"), Some("float"));
        assert_eq!(gone_call("Error"), None);
        let call = gone_call_error(Span::default(), "conv", "parse_float", "float");
        assert_eq!(call.message, "conv.parse_float is float.from_str now");
        assert_eq!(call.labels[0].message, "write float.from_str(…)");
        for (uses, hint) in [
            (&["int"][..], "write import \"std:int\""),
            (&["float"], "write import \"std:float\""),
            (
                &["float", "int"],
                "write import \"std:int\"; import \"std:float\"",
            ),
            (&[], "write import \"std:int\" or import \"std:float\""),
        ] {
            let uses: BTreeSet<&str> = uses.iter().copied().collect();
            let error = strconv_gone(Span::default(), "std:strconv", &uses);
            assert_eq!(error.message, "\"std:strconv\" is gone");
            assert_eq!(error.labels[0].message, hint, "{uses:?}");
        }
        let mut std = bindings(&[]);
        std.bind_gone("conv");
        assert!(std.is_gone("conv") && !std.is_gone("strconv"));
        assert_eq!(std.bound("conv"), None, "a gone import binds no package");
    }

    #[test]
    fn the_retired_schedule_import_stands_for_the_kinds_written_bare() {
        let mut retired = bindings(&[("service:manual", "manual"), ("service:interval", "every")]);
        retired.import_retired();
        assert_eq!(retired.service_kind("daily", false), Some(("daily", None)));
        assert_eq!(retired.service_kind("daily", true), Some(("daily", None)));
        assert_eq!(
            retired.service_kind("manual", false),
            Some(("manual", None))
        );
        assert_eq!(
            retired.service_kind("interval", false),
            None,
            "imported under another name"
        );
        assert!(matches!(
            retired.service_kind("fswatch", false),
            Some(("fswatch", Some(_)))
        ));
        assert_eq!(
            retired.retired_imports(["manual", "monthly", "daily", "daily", "fswatch", "interval"]),
            ["service:daily", "service:monthly"]
        );
        assert_eq!(
            retired.retired_imports(["fswatch", "every"]),
            [] as [&str; 0]
        );
        let split = schedule_split(Span::default(), &["service:daily", "service:monthly"]);
        assert_eq!(
            split.message,
            "\"core:schedule\" was split so that each schedule kind is its own package"
        );
        assert_eq!(
            split.labels[0].message,
            "write import \"service:daily\"; import \"service:monthly\""
        );
        assert_eq!(
            split.labels[1].message,
            "the schedule kinds' packages are service:interval, service:daily, service:hourly, \
             service:monthly, service:manual"
        );
        assert_eq!(
            schedule_split(Span::default(), &[]).labels[0].message,
            "delete this import"
        );
    }

    #[test]
    fn types_resolve_through_their_import_or_need_it() {
        let none = bindings(&[]);
        let runtime = bindings(&[("afkd", "rt"), ("service:webhook", "webhook")]);
        assert_eq!(
            runtime.std_type(&["rt", "Run"]),
            StdType::Found(Type::Run, None)
        );
        assert_eq!(
            runtime.std_type(&["rt", "Daemon_Error"]),
            StdType::Found(Type::Error(ErrorOf::Daemon), None)
        );
        assert!(matches!(
            none.std_type(&["afkd", "Run"]),
            StdType::Found(Type::Run, Some(StdFix::Import { path: "afkd", .. }))
        ));
        assert!(matches!(
            runtime.std_type(&["Process_Result"]),
            StdType::Found(Type::ProcessResult, Some(StdFix::Rename { .. }))
        ));
        assert_eq!(
            none.std_type(&["fs", "Eror"]),
            StdType::Unknown("did you mean \"fs.Error\"?".into())
        );
        assert_eq!(none.std_type(&["kanban", "Card"]), StdType::NotStd);
        // The webhook's request and the agent and reply types were never the runtime's.
        for ty in ["Webhook_Request", "Agent", "Reply", "Claude_Reply"] {
            assert!(
                matches!(none.std_type(&["afkd", ty]), StdType::Unknown(_)),
                "afkd.{ty}"
            );
        }
        assert_eq!(
            none.std_type(&["afkd", "Result"]),
            StdType::Unknown("write Result[T, E], as in Result[str, fs.Error]".into())
        );
    }

    #[test]
    fn core_types_rename_to_afkd() {
        let rename = |std: &StdBindings, ty: &str| match std.std_type(&["core", ty]) {
            StdType::Found(
                found,
                Some(StdFix::Rename {
                    old,
                    new,
                    path,
                    add_import,
                }),
            ) => {
                assert_eq!((old, path), (format!("core.{ty}"), "afkd"));
                (found, new, add_import)
            }
            other => panic!("core.{ty} is renamed: {other:?}"),
        };
        let none = bindings(&[]);
        assert_eq!(rename(&none, "Run"), (Type::Run, "afkd.Run".into(), true));
        assert_eq!(
            rename(&none, "Process_Error"),
            (
                Type::Error(ErrorOf::Process),
                "afkd.Process_Error".into(),
                true
            )
        );
        let imported = bindings(&[("afkd", "afkd")]);
        assert_eq!(
            rename(&imported, "Outcome"),
            (Type::Outcome, "afkd.Outcome".into(), false)
        );
        let aliased = bindings(&[("afkd", "rt")]);
        assert_eq!(rename(&aliased, "Run"), (Type::Run, "rt.Run".into(), false));
        let fix = StdFix::Rename {
            old: "core.Run".into(),
            new: "afkd.Run".into(),
            path: "afkd",
            add_import: true,
        };
        let error = std_fix_error(Span::default(), &fix);
        assert_eq!(error.message, "core.Run is now afkd.Run");
        assert_eq!(
            error.labels[0].message,
            "write afkd.Run, and add import \"afkd\" at the top of the file"
        );
        assert!(writes_core(&error) && needs_std_import(&error));
        // A type the runtime never had is no std spelling at all.
        for ty in [
            "Agent",
            "Reply",
            "Claude_Reply",
            "Webhook_Request",
            "Servce",
        ] {
            assert_eq!(none.std_type(&["core", ty]), StdType::NotStd, "core.{ty}");
        }
    }

    #[test]
    fn a_missing_import_is_an_error_carrying_the_note_the_gate_reads() {
        let fix = StdFix::Import {
            path: "service:daily",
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
