//! The std collections (reference §12.5, §14): `std`, the library, `svc`, its compiled-in
//! service kinds, and `ai`, the agent kinds the load declares, beside `afkd`, the
//! runtime's own package, each imported by path as any package is. Nothing
//! beyond the keywords and the prelude is ambient. The resolver and the checker read every
//! std name through the four lookups of [`StdBindings`], so the two cannot disagree. A std
//! name used without its import, or a spelling the checker recognises as one, still resolves
//! so the checker can type it, and is reported once per file as a [`StdFix`].

use std::collections::{BTreeMap, BTreeSet};

use crate::agent::{self, AgentDecl};
use crate::diag::{Diagnostic, Span};
#[cfg(any(test, feature = "testutil"))]
use crate::diag::{LabelKind, Severity};
use crate::manifest::KIND_TYPES;
use crate::stdlib;
use crate::suggest::nearest;
use crate::types::{
    AgentKind, Described, EnumType, ErrorOf, StdTypeDoc, Type, EFFORT, EFFORT_TYPE, MESSAGE,
};

/// The std collections, by the name an import path starts with: `std:fs`, `svc:daily`,
/// `ai:claude`.
pub const COLLECTIONS: [&str; 3] = ["std", "svc", "ai"];

/// The import path of the runtime's own package, which is in no collection: `afkd`.
pub(crate) const RUNTIME: &str = "afkd";

/// The import paths that name no package but that the loader recognises as meaning the
/// runtime's own package, each the [`runtime_moved`] error.
const RETIRED_RUNTIME: [&str; 2] = ["core", "core:daemon"];

/// One package of `afkd`, `std` or `svc`; an `ai` package is its kind's
/// [`AgentDecl`].
#[derive(Debug, PartialEq, Eq)]
pub struct StdPackage {
    /// Its import path: `afkd`, `std:fs`.
    pub path: &'static str,
    /// The name its import binds when it has no `as`.
    pub binds: &'static str,
    /// The service kind it provides (§13), which is that name: a `svc` package's.
    pub kind: Option<&'static str>,
    /// The types it declares, written `<name>.<Type>`, each described with its fields and
    /// values.
    pub(crate) types: &'static [StdTypeDoc],
    /// Whether code reads functions or values off its name, a namespace, which still
    /// resolves, as an error, without its import.
    namespace: bool,
}

/// A std package of any collection: one of [`PACKAGES`], or the `ai` package of a kind
/// the load declares, which binds the kind's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageRef {
    /// A package of `afkd`, `std` or `svc`.
    Std(&'static StdPackage),
    /// The `ai` package of a declared kind.
    Agent(&'static AgentDecl),
}

impl PackageRef {
    /// Its import path: `afkd`, `std:fs`, `ai:claude`.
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

    /// The service kind it provides (§13): a `svc` package's.
    #[must_use]
    pub fn kind(self) -> Option<&'static str> {
        match self {
            Self::Std(package) => package.kind,
            Self::Agent(_) => None,
        }
    }

    /// The agent kind it provides (§9.2): an `ai` package's.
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
            Self::Std(package) => package.types.iter().map(|doc| doc.name).collect(),
            Self::Agent(decl) => decl.types.iter().map(String::as_str).collect(),
        }
    }

    /// The types it declares, each with its description, fields and values, in the order
    /// of [`PackageRef::types`]. An agent package's are its kind's `decl.types` read
    /// against the manifest's [`KIND_TYPES`]: an Agent or a Session keeps the spend fields
    /// the kind declares, and an Effort has no values, only the kind's `effort` words.
    #[must_use]
    pub(crate) fn type_docs(self) -> Vec<TypeDoc> {
        match self {
            Self::Std(package) => package
                .types
                .iter()
                .map(|doc| TypeDoc {
                    name: doc.name,
                    description: doc.description,
                    fields: doc.fields.to_vec(),
                    values: doc.values.to_vec(),
                    words: Vec::new(),
                })
                .collect(),
            Self::Agent(decl) => decl
                .types
                .iter()
                .filter_map(|ty| KIND_TYPES.iter().find(|doc| doc.name == ty))
                .map(|doc| {
                    let fields = match doc.name {
                        "Agent" | "Session" => decl
                            .spend
                            .iter()
                            .filter_map(|spend| doc.fields.iter().find(|f| f.name == spend))
                            .copied()
                            .collect(),
                        _ => doc.fields.to_vec(),
                    };
                    let words = if doc.name == EFFORT_TYPE {
                        decl.words_of(EFFORT)
                            .unwrap_or_default()
                            .iter()
                            .map(String::as_str)
                            .collect()
                    } else {
                        Vec::new()
                    };
                    TypeDoc {
                        name: doc.name,
                        description: doc.description,
                        fields,
                        values: doc.values.to_vec(),
                        words,
                    }
                })
                .collect(),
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

/// One type of a package with what describes it: [`PackageRef::type_docs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TypeDoc {
    /// Its name in its package: `Weekday`.
    pub(crate) name: &'static str,
    /// What it is, one line.
    pub(crate) description: &'static str,
    /// The fields the checker reads off it, each described.
    pub(crate) fields: Vec<Described>,
    /// An enum's values, each described: a std enum's own. An agent package's Effort has
    /// none.
    pub(crate) values: Vec<Described>,
    /// An agent package's Effort: the kind's `effort` words, which are the manifest's and
    /// have no description. Empty for any other type.
    pub(crate) words: Vec<&'static str>,
}

/// The description a std enum has where a user's `///` text would be: its own text, then a
/// blank line, then one `name: text` line per value, as `check/reply.rs` joins a user
/// enum's. An agent package's Effort has its own text only, as its values are the
/// manifest's words. `None` for a user's or a plugin's enum, and for a type no package
/// declares. `agents` declares the agent kinds.
#[must_use]
pub(crate) fn std_enum_description(e: &EnumType, agents: &'static [AgentDecl]) -> Option<String> {
    let (owner, name) = e.name.as_ref()?;
    let package = all(agents).find(|package| match package {
        PackageRef::Std(std) => std.path == owner,
        PackageRef::Agent(decl) => decl.kind == *owner,
    })?;
    let doc = package
        .type_docs()
        .into_iter()
        .find(|doc| format!("{}.{}", package.binds(), doc.name) == *name)?;
    let lines = crate::reply::member_lines(
        doc.values
            .iter()
            .map(|value| (value.name, Some(value.description))),
    );
    Some(match lines {
        Some(lines) => format!("{}\n\n{lines}", doc.description),
        None => doc.description.to_owned(),
    })
}

/// The fields of an error type: its `message` (§2.9).
const MESSAGE_ONLY: &[Described] = &[MESSAGE];

/// The error type of a package whose calls fail with `description`.
const fn error_type(description: &'static str) -> StdTypeDoc {
    StdTypeDoc::new("Error", description).fields(MESSAGE_ONLY)
}

/// An `afkd` or `std` package, which provides no kind.
const fn std_package(
    path: &'static str,
    binds: &'static str,
    types: &'static [StdTypeDoc],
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

/// A `svc` package, whose one service kind is the name it binds.
const fn kind(path: &'static str, binds: &'static str) -> StdPackage {
    StdPackage {
        kind: Some(binds),
        ..std_package(path, binds, &[], false)
    }
}

/// The packages of `afkd`, `std` and `svc`, in that order; the `ai` packages, which
/// come after them, are the load's declared kinds'.
pub const PACKAGES: [StdPackage; 31] = [
    std_package(RUNTIME, "afkd", &crate::types::AFKD_TYPES, true),
    std_package(
        "std:fs",
        "fs",
        &[
            StdTypeDoc::new(
                "Error",
                "Why a file call failed: the `Err` of every `fs` read and write.",
            )
            .fields(&[
                MESSAGE,
                Described::new("path", "The path as the call was given it."),
            ]),
            StdTypeDoc::new(
                "Stat",
                "What `fs.stat` reads of a file, a directory or a link.",
            )
            .fields(&[
                Described::new("size", "The entry's size in bytes."),
                Described::new("modified", "When the entry's content was last modified."),
                Described::new("changed", "When the entry's metadata last changed."),
                Described::new("is_file", "Whether the entry is a regular file."),
                Described::new("is_dir", "Whether the entry is a directory."),
                Described::new("is_link", "Whether the entry is a symbolic link."),
            ]),
        ],
        true,
    ),
    std_package(
        "std:git",
        "git",
        &[error_type(
            "Why a `git` call failed: the `Err` of the `git` reads and writes.",
        )],
        true,
    ),
    std_package("std:env", "env", &[], true),
    std_package(
        "std:time",
        "time",
        &[
            StdTypeDoc::new(
                "Time",
                "A moment: what `time.now`, `time.from_unix`, `time.today`, `time.add` and `time.parse` give.",
            ),
            StdTypeDoc::new(
                "Weekday",
                "A day of the week, Monday first, which `time.weekday` gives and a `daily` or `hourly` service's `day` takes.",
            )
            .values(&[
                Described::new("Mon", "Monday."),
                Described::new("Tue", "Tuesday."),
                Described::new("Wed", "Wednesday."),
                Described::new("Thu", "Thursday."),
                Described::new("Fri", "Friday."),
                Described::new("Sat", "Saturday."),
                Described::new("Sun", "Sunday."),
            ]),
            error_type("Why `time.parse` could not read its text by its layout."),
        ],
        true,
    ),
    std_package(
        "std:int",
        "int",
        &[error_type("Why `int.from_str` could not read its text as an int.")],
        true,
    ),
    std_package(
        "std:float",
        "float",
        &[error_type(
            "Why `float.from_str` could not read its text as a float.",
        )],
        true,
    ),
    std_package(
        "std:bool",
        "bool",
        &[error_type(
            "Why `bool.from_str` could not read its text as a bool.",
        )],
        true,
    ),
    std_package("std:duration", "duration", &[], true),
    std_package(
        "std:json",
        "json",
        &[StdTypeDoc::new(
            "Error",
            "Why `json.decode` could not read its text as its type.",
        )
        .fields(&[
            MESSAGE,
            Described::new(
                "path",
                "The place where the text falls short of `json.decode`'s type.",
            ),
        ])],
        true,
    ),
    std_package("std:io", "io", &[], true),
    std_package("std:os", "os", &[], true),
    std_package(
        "std:re",
        "re",
        &[error_type(
            "Why a `re` call failed: the `Err` of `re.match`, `re.find_all` and `re.replace`.",
        )],
        true,
    ),
    std_package("std:math", "math", &[], true),
    std_package(
        "std:csv",
        "csv",
        &[StdTypeDoc::new(
            "Error",
            "Why `csv.decode` or `csv.decode_rows` could not read its text as CSV.",
        )
        .fields(&[
            MESSAGE,
            Described::new("line", "The line, from 1, where the text stops being CSV."),
            Described::new(
                "column",
                "The character, from 1, on that line where the text stops being CSV.",
            ),
        ])],
        true,
    ),
    std_package(
        "std:net",
        "net",
        &[
            StdTypeDoc::new(
                "Http_Error",
                "Why no answer came to a request: the `Err` of `net.http_get`, `net.http_post` and `net.http_request`.",
            )
            .fields(MESSAGE_ONLY),
            StdTypeDoc::new(
                "Http_Response",
                "The answer to a request: the `Ok` of `net.http_get`, `net.http_post` and `net.http_request`.",
            )
            .fields(&[
                Described::new("status", "The response's HTTP status code."),
                Described::new(
                    "headers",
                    "Each response header by its name, as a `map[str, str]`.",
                ),
                Described::new("body", "The response's body, as text."),
            ]),
        ],
        true,
    ),
    std_package("std:path", "path", &[], true),
    std_package("std:str", "str", &[], true),
    std_package("std:rnd", "rnd", &[], true),
    std_package("std:fn", "fn", &[], true),
    std_package("std:list", "list", &[], true),
    std_package("std:map", "map", &[], true),
    std_package("std:result", "result", &[], true),
    std_package("std:test", "test", &[], true),
    kind("svc:interval", "interval"),
    kind("svc:daily", "daily"),
    kind("svc:hourly", "hourly"),
    kind("svc:monthly", "monthly"),
    kind("svc:manual", "manual"),
    kind("svc:fswatch", "fswatch"),
    StdPackage {
        types: &[StdTypeDoc::new(
            "Request",
            "The HTTP request that rang a webhook service, which its `on_run` is passed.",
        )
        .fields(&[
            Described::new("method", "The method as sent, such as `POST`."),
            Described::new(
                "path",
                "The path with its secret replaced, `/hook/***`, then `?` and the query string when one was sent.",
            ),
            Described::new("body", "The body, as text."),
            Described::new(
                "headers",
                "Each header by its lower-cased name, its value trimmed.",
            ),
        ])],
        ..kind("svc:webhook", "webhook")
    },
];

/// The packages of the schedule kinds, in the collection's order (§13).
const SCHEDULE_PACKAGES: [&str; 5] = [
    "svc:interval",
    "svc:daily",
    "svc:hourly",
    "svc:monthly",
    "svc:manual",
];

/// An import path that names no package but that the resolver recognises as meaning the
/// five kinds of [`SCHEDULE_PACKAGES`]; importing it is the [`schedule_split`] error.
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
/// agent package's `Effort` or `time.Weekday`; `None` for any other type or name.
pub(crate) fn std_enum(ns: &str, ty: &str, agents: &'static [AgentDecl]) -> Option<Type> {
    type_of(by_name(ns, agents)?, ty).filter(|ty| matches!(ty, Type::Enum(_)))
}

/// The std package that provides service kind `kind`.
fn of_kind(kind: &str) -> Option<&'static StdPackage> {
    PACKAGES.iter().find(|p| p.kind == Some(kind))
}

/// The names the std imports bind by default, in the collections' order: `afkd`, `fs`,
/// `git`, `env`, `time`, `int`, `float`, `bool`, `json`, `io`, `os`, `re`, `math`, `csv`,
/// `net`, `path`, `str`, `rnd`, `fn`, `list`, `map`, `result`, `interval`, `daily`,
/// `hourly`, `monthly`, `manual`, `fswatch`, `webhook`, then the kinds `agents` declares.
#[cfg(any(test, feature = "testutil"))]
#[must_use]
pub fn std_names(agents: &'static [AgentDecl]) -> Vec<&'static str> {
    all(agents).map(PackageRef::binds).collect()
}

/// Every std import path, in the collections' order, `agents` declaring the agent kinds.
#[must_use]
pub fn paths(agents: &'static [AgentDecl]) -> Vec<&'static str> {
    all(agents).map(PackageRef::path).collect()
}

/// Whether an import path names a std package rather than a config package: `afkd`, `core`,
/// which the loader recognises as meaning it, or any path with a `:`, which a directory's
/// never has.
pub(crate) fn is_std_path(path: &str) -> bool {
    path == RUNTIME || path == RETIRED_RUNTIME[0] || path.contains(':')
}

/// The std package import path `path` names, or the error at `span` saying why it names
/// none: an unknown collection, or no such package in its collection, whose hint writes the
/// import of the package whose calls the path's name begins ([`calls_hint`]), else the path
/// it is nearest.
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
        return Err(Diagnostic::error(span, unknown_path(path)).hint(format!(
            "the library comes from std, as in import \"std:fs\", service kinds from \
                 svc, as in import \"svc:daily\", and agent kinds from ai{agent}; \
                 the runtime's own package is import \"afkd\""
        )));
    }
    let all: Vec<&str> = paths(agents)
        .into_iter()
        .filter(|p| p.split(':').next() == Some(collection))
        .collect();
    let listed = match collection {
        "svc" => "the service packages are",
        "ai" => "the agent packages are",
        _ => "the std packages are",
    };
    let hint = calls_hint(path, agents).unwrap_or_else(|| match nearest(path, &all) {
        Some(near) => format!("did you mean import \"{near}\"?"),
        None => "import one of the packages the note lists".to_owned(),
    });
    Err(Diagnostic::error(span, unknown_path(path))
        .hint(hint)
        .note(format!("{listed} {}", all.join(", "))))
}

/// The hint for `path`, which names no package of its collection, when its name and a `_`
/// begin the calls of exactly one package there: that package's import and those calls,
/// `write import "std:fs" for fs.remove_file and fs.remove_dir` for `std:remove`. `None` when
/// they begin no package's calls, or the calls of more than one.
fn calls_hint(path: &str, agents: &'static [AgentDecl]) -> Option<String> {
    let (collection, leaf) = path.split_once(':').filter(|(_, leaf)| !leaf.is_empty())?;
    let word = format!("{leaf}_");
    let mut begun = all(agents)
        .filter(|p| p.path().split(':').next() == Some(collection))
        .filter_map(|package| {
            let calls: Vec<String> = stdlib::members(package.binds(), agents)
                .into_iter()
                .filter(|call| call.starts_with(&word))
                .map(|call| format!("{}.{call}", package.binds()))
                .collect();
            (!calls.is_empty()).then_some((package, calls))
        });
    let (package, calls) = begun.next()?;
    if begun.next().is_some() {
        return None;
    }
    let calls: Vec<&str> = calls.iter().map(String::as_str).collect();
    Some(format!(
        "write import \"{}\" for {}",
        package.path(),
        crate::resolve::and_list(&calls)
    ))
}

/// The headline for import path `path` when it names no std package: its collection is
/// unknown, `unknown collection "core"`, or its collection has no such package,
/// `unknown std package "std:strconf"`. A path the loader recognises gets the same.
fn unknown_path(path: &str) -> String {
    let collection = path.split(':').next().unwrap_or(path);
    let what = match collection {
        _ if !COLLECTIONS.contains(&collection) => {
            return format!("unknown collection \"{collection}\"");
        }
        "svc" => "service package",
        "ai" => "agent package",
        _ => "std package",
    };
    format!("unknown {what} \"{path}\"")
}

/// The error for `import "core:schedule"` at `span`, the unknown collection any `core:` path
/// is, whose hint writes `paths`, the imports of the schedule kinds the file writes bare, in
/// its place.
pub(crate) fn schedule_split(span: Span, paths: &[&str]) -> Diagnostic {
    let hint = if paths.is_empty() {
        "delete this import".to_owned()
    } else {
        let imports: Vec<String> = paths.iter().map(|p| format!("import \"{p}\"")).collect();
        format!("write {}", imports.join("; "))
    };
    Diagnostic::error(span, unknown_path(SCHEDULE))
        .hint(hint)
        .note(format!(
            "the schedule kinds' packages are {}",
            SCHEDULE_PACKAGES.join(", ")
        ))
}

/// The import paths that name no package but whose calls the resolver recognises as meaning
/// the parses `int.from_str` and `float.from_str`: importing one is the [`strconv_gone`]
/// error.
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

/// The error at `span` for a call of the [`GONE`] package read off `name`, which names no
/// package: the unknown name it is, whose hint writes `ns.from_str`, the parse the call
/// means ([`gone_call`]).
pub(crate) fn gone_call_error(span: Span, name: &str, ns: &str) -> Diagnostic {
    Diagnostic::error(span, format!("unknown name \"{name}\""))
        .hint(format!("write {ns}.from_str(…)"))
}

/// The error at `span` for an import of `path`, a [`GONE`] one: the unknown package or
/// collection any misspelt path there is, whose hint writes the imports of `uses`, the std
/// namespaces whose `from_str` a call the file reads off it means, or of either when it reads
/// none.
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
    Diagnostic::error(span, unknown_path(path)).hint(hint)
}

/// Whether `name` is a std package's default name that is also a prelude word (§3.4,
/// §14.1): `int` and `float`, each the package that reads its type from text and the
/// prelude's conversion. A bare one is the prelude's; one a `.` follows is the package's.
pub(crate) fn shares_prelude_name(name: &str) -> bool {
    PACKAGES.iter().any(|p| p.binds == name) && crate::resolve::PRELUDE.contains(&name)
}

/// Whether a std package binds `name`, a reserved word, by its default name (§2.5, §14.28):
/// `test`, the package of the functions a test calls. Importing a package under that word as
/// an alias stays refused, as does any other package's use of it.
pub(crate) fn binds_reserved_word(name: &str) -> bool {
    shares_prelude_name(name) || (name == "test" && PACKAGES.iter().any(|p| p.binds == name))
}

/// The `svc` package a `core:<kind>` import path means: the package of service kind
/// `<kind>`, which is in the `svc` collection; `None` for any other path.
pub(crate) fn moved_kind(path: &str) -> Option<&'static StdPackage> {
    path.strip_prefix("core:").and_then(of_kind)
}

/// The error at `span` for an import of `package`, a service kind's, as `core:<kind>`, which
/// the file binds as `alias` when it has one: the unknown collection it is, whose hint is the
/// import to write in its place.
pub(crate) fn kind_moved(span: Span, package: &StdPackage, alias: Option<&str>) -> Diagnostic {
    Diagnostic::error(span, unknown_path(&format!("core:{}", package.binds)))
        .hint(write_import(package.path, alias))
}

/// Whether `diagnostic` is an error headed `message` with a hint that starts with `hint`,
/// which is how a recognised spelling is told from a misspelt one with the same headline.
#[cfg(any(test, feature = "testutil"))]
fn hints_at(diagnostic: &Diagnostic, message: &str, hint: &str) -> bool {
    diagnostic.severity == Severity::Error
        && diagnostic.message == message
        && diagnostic
            .labels
            .iter()
            .any(|l| l.kind == LabelKind::Hint && l.message.starts_with(hint))
}

/// Whether `diagnostic` is the error for a service kind imported from `core`,
/// `core:schedule` among them. The repo's own files and examples must give none.
#[cfg(any(test, feature = "testutil"))]
#[must_use]
pub fn imports_a_service_kind_from_core(diagnostic: &Diagnostic) -> bool {
    hints_at(diagnostic, &unknown_path("core"), "write import \"svc:")
}

/// The `ai` package a `vendor:<kind>` import path means: the package of agent kind
/// `<kind>` of `agents`; `None` for any other path.
pub(crate) fn moved_agent(path: &str, agents: &'static [AgentDecl]) -> Option<&'static AgentDecl> {
    path.strip_prefix("vendor:")
        .and_then(|kind| agent::find(agents, kind))
}

/// The error at `span` for an import of `decl`'s package as `vendor:<kind>`, which the file
/// binds as `alias` when it has one: the unknown collection it is, whose hint is the import
/// to write in its place.
pub(crate) fn agent_moved(span: Span, decl: &AgentDecl, alias: Option<&str>) -> Diagnostic {
    Diagnostic::error(span, unknown_path(&format!("vendor:{}", decl.kind)))
        .hint(write_import(&decl.path, alias))
}

/// Whether `diagnostic` is the error for a way of writing an agent that the checker
/// recognises but the language does not have: an import as `vendor:<kind>`, a reply type
/// written on an agent or a session, as the `-> T` of an agent block, the `[T]` of
/// `claude.agent[T](…)`, the `[T]` of `claude.Agent[T]` or `claude.Session[T]`, or the
/// `-> T` after a type, a conversation opened with `session_open`, a local agent declared as
/// a block, `x := agent(kind) { … }`, or an agent declared with `::` and made by its call,
/// `name :: claude.agent(…)`, `agents` declaring the agent kinds. The repo's own files and
/// examples must give none.
#[cfg(any(test, feature = "testutil"))]
#[must_use]
pub fn writes_a_retired_agent_spelling(diagnostic: &Diagnostic, agents: &[AgentDecl]) -> bool {
    let session_open = format!("has no value \"{}\"", stdlib::SESSION_OPEN);
    diagnostic.severity == Severity::Error
        && (agents.iter().any(|decl| {
            hints_at(
                diagnostic,
                &unknown_path("vendor"),
                &format!("write import \"{}\"", decl.path),
            )
        }) || diagnostic.message == crate::parser::REPLY_ARROW
            || diagnostic
                .message
                .ends_with(crate::check::TAKES_NO_REPLY_TYPE)
            || (diagnostic.message.starts_with("std package ")
                && diagnostic.message.ends_with(&session_open))
            || [
                crate::check::LOCAL_AGENT_BLOCK,
                crate::check::CONSTANT_AGENT_CALL,
            ]
            .iter()
            .any(|form| diagnostic.message.starts_with(&format!("{form}: "))))
}

/// The `std` package a `core:<leaf>` import path means: the library package `std:<leaf>`;
/// `None` for any other path.
pub(crate) fn moved_std(path: &str) -> Option<&'static StdPackage> {
    let leaf = path.strip_prefix("core:")?;
    PACKAGES
        .iter()
        .find(|p| p.path.strip_prefix("std:") == Some(leaf))
}

/// The error at `span` for an import of `package`, a library package, as `core:<name>`,
/// which the file binds as `alias` when it has one: the unknown collection it is, whose hint
/// is the import to write in its place.
pub(crate) fn std_moved(span: Span, package: &StdPackage, alias: Option<&str>) -> Diagnostic {
    Diagnostic::error(span, unknown_path(&format!("core:{}", package.binds)))
        .hint(write_import(package.path, alias))
}

/// Whether `diagnostic` is the error for a library package imported from `core`,
/// `core:strconv` among them. The repo's own files and examples must give none.
#[cfg(any(test, feature = "testutil"))]
#[must_use]
pub fn imports_the_library_from_core(diagnostic: &Diagnostic) -> bool {
    hints_at(diagnostic, &unknown_path("core"), "write import \"std:")
}

/// The `afkd` package a path the loader recognises as meaning it names, `core` or
/// `core:daemon`; `None` for any other path.
pub(crate) fn moved_runtime(path: &str) -> Option<&'static StdPackage> {
    RETIRED_RUNTIME.contains(&path).then(|| known(RUNTIME))
}

/// The error at `span` for an import of `path`, one of [`RETIRED_RUNTIME`], which the file
/// binds as `alias` when it has one: the unknown collection it is, whose hint is the import of
/// the runtime's own package to write in its place.
pub(crate) fn runtime_moved(span: Span, path: &str, alias: Option<&str>) -> Diagnostic {
    Diagnostic::error(span, unknown_path(path)).hint(write_import(RUNTIME, alias))
}

/// Whether `diagnostic` is the error for a spelling of the runtime's own package that the
/// checker recognises but the language does not have: an import of `core` or `core:daemon`, a
/// `core.<Type>`, or a daemon call read off `daemon`. The repo's own files and examples must
/// give none.
#[cfg(any(test, feature = "testutil"))]
#[must_use]
pub fn writes_core(diagnostic: &Diagnostic) -> bool {
    let message = diagnostic.message.as_str();
    hints_at(
        diagnostic,
        &unknown_path("core"),
        &write_import(RUNTIME, None),
    ) || (diagnostic.severity == Severity::Error
        && ((message.starts_with("unknown type \"core.")
            && diagnostic
                .labels
                .iter()
                .any(|l| l.kind == LabelKind::Hint && l.message.starts_with("write afkd.")))
            || message == "unknown name \"daemon\""))
}

/// The hint of an import that means another package: the import of `path`, written in its
/// place with the file's `alias` when it has one.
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
    if is_namespace(ns, agents) {
        "std namespace"
    } else {
        "std package"
    }
}

/// Whether the std package a value target `ns` names is one code reads values off: a
/// namespace. A name no package has is read as one.
pub(crate) fn is_namespace(ns: &str, agents: &'static [AgentDecl]) -> bool {
    by_name(ns, agents).is_none_or(PackageRef::namespace)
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
    /// The agent kinds the load declares, each with its `ai` package.
    agents: &'static [AgentDecl],
    /// Each name a std import binds, with that package's path and the span of the name:
    /// the `as` name, or the path.
    bound: BTreeMap<String, (&'static str, Span)>,
    /// The path of every std package the file imports, whatever name it is under.
    imported: BTreeSet<&'static str>,
    /// Whether the file imports `core:schedule`, the [`schedule_split`] error.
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

    /// Records that the file imports `core:schedule`, the [`schedule_split`] error.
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
    /// does not import it: an `ai` import bound to `name`, or the kind of that default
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
    /// beside `import "svc:webhook" as hook`, `claude.agent(…)` beside
    /// `import "ai:claude" as claude_agent`.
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
    /// segment, of a std package the file does not import ([`StdFix`]), or a spelling the
    /// checker recognises as meaning a type ([`StdFix`]); else the hint for an unknown one, or
    /// [`StdType::NotStd`].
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

    /// `core.<ty>`, which the checker recognises as meaning the `afkd` type `ty`;
    /// [`StdType::NotStd`] for any other `ty`.
    fn core_type(&self, ty: &str) -> StdType {
        if Type::afkd(ty).is_none() {
            return StdType::NotStd;
        }
        self.renamed(&format!("{}.{ty}", RETIRED_RUNTIME[0]), RUNTIME, ty)
    }

    /// `old`, a spelling the checker recognises as meaning type `ty` of the package at
    /// `path`, one of [`PACKAGES`].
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
/// `afkd.Result` is the error that writes a `result[T, E]` (§2.9).
fn type_in(package: PackageRef, name: &str, ty: &str, fix: Option<StdFix>) -> StdType {
    if package.path() == RUNTIME && ty == "Result" {
        return StdType::Unknown("write result[T, E], as in result[str, fs.Error]".to_owned());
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
        "svc:webhook" => Some(Type::WebhookRequest),
        "std:time" if ty == "Time" => Some(Type::Time),
        "std:time" if ty == "Weekday" => Some(Type::weekday()),
        "std:net" if ty == "Http_Response" => Some(Type::HttpResponse),
        "std:net" => Some(Type::Error(ErrorOf::Http)),
        "std:fs" if ty == "Stat" => Some(Type::FsStat),
        // git, int, float, json, re and csv, whose one type is their error, and
        // fs's and time's error.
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
    /// A std type, and its fix if it is not imported or written in a spelling the checker
    /// recognises as it.
    Found(Type, Option<StdFix>),
    /// Not a type of the std package it names; the hint says what is.
    Unknown(String),
    /// Not a std type's spelling.
    NotStd,
}

/// A std name a file uses without its import, or a spelling the checker recognises as one:
/// an error whose hint is the fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StdFix {
    /// A name of the std package at `path`, which the file does not import: `what` is
    /// how the error names it, `fs` or `service kind daily`.
    Import { path: &'static str, what: String },
    /// A spelling `old`, no type of the language, that the checker recognises as meaning
    /// what the file writes `new`, from the std package at `path`; `add_import` when the file
    /// does not import it.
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

/// What one missing-import or recognised-spelling error per file covers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StdFixKey {
    /// A missing import, by its path.
    Import(&'static str),
    /// A recognised spelling, by itself.
    Rename(String),
}

/// What every missing-import or recognised-spelling error notes, and `needs_std_import` looks
/// for: of the runtime's own package `afkd` or of any collection, `std`, `svc` or
/// `ai`.
const IMPORT_NOTE: &str = "a name from a std collection needs its import in each file that uses it";

/// The error for `fix`, a missing import or a recognised spelling, first used at `span`: a
/// recognised spelling is the unknown type any misspelling there is.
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
            crate::resolve::unknown_type(span, old, hint)
        }
    };
    diagnostic.note(IMPORT_NOTE)
}

/// Whether `diagnostic` is a missing std import or a recognised spelling of a std name. The
/// repo's own files and examples must give none.
#[cfg(any(test, feature = "testutil"))]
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
    use crate::types::{agent_fields, builtin_field, AgentKind, AFKD_TYPES, SERVICE_FIELDS};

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
                "std:duration",
                "std:json",
                "std:io",
                "std:os",
                "std:re",
                "std:math",
                "std:csv",
                "std:net",
                "std:path",
                "std:str",
                "std:rnd",
                "std:fn",
                "std:list",
                "std:map",
                "std:result",
                "std:test",
                "svc:interval",
                "svc:daily",
                "svc:hourly",
                "svc:monthly",
                "svc:manual",
                "svc:fswatch",
                "svc:webhook",
                "ai:claude",
                "ai:codex"
            ]
        );
        assert_eq!(
            std_names(agents()),
            [
                "afkd", "fs", "git", "env", "time", "int", "float", "bool", "duration", "json",
                "io", "os", "re", "math", "csv", "net", "path", "str", "rnd", "fn", "list", "map",
                "result", "test", "interval", "daily", "hourly", "monthly", "manual", "fswatch",
                "webhook", "claude", "codex"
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
            (vec!["claude", "codex"], vec!["ai:claude", "ai:codex"]),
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
                "{path} is svc:fswatch's shape"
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
                collection == Some("svc"),
                "{} is a service package exactly when it provides a service kind",
                package.path()
            );
            assert_eq!(
                package.agent().is_some(),
                collection == Some("ai"),
                "{} is an agent package exactly when it provides an agent kind",
                package.path()
            );
        }
        for package in all(agents()) {
            for ty in package.types() {
                assert!(type_of(package, ty).is_some(), "{}.{ty}", package.path());
                assert!(
                    crate::naming::Case::Ada.fits(ty),
                    "{}.{ty} is Ada_Case, as every package type is",
                    package.path()
                );
            }
        }
        assert_eq!(
            pkg(RUNTIME).types(),
            AFKD_TYPES.map(|doc| doc.name),
            "afkd declares the runtime types"
        );
        for retired in RETIRED_RUNTIME {
            assert_eq!(
                package(retired, agents()),
                None,
                "{retired} names no package"
            );
        }
        assert_eq!(
            type_of(pkg("svc:webhook"), "Request").map(|t| t.to_string()),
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
        assert_eq!(type_of(pkg("std:time"), "Weekday"), Some(Type::weekday()));
        // `time.Weekday` is an enum, read as `time.Weekday.Fri`; `time.Time` is none.
        assert_eq!(std_enum("time", "Weekday", agents()), Some(Type::weekday()));
        assert_eq!(std_enum("time", "Time", agents()), None);
        assert_eq!(
            type_of(pkg("std:net"), "Http_Response").map(|t| t.to_string()),
            Some("net.Http_Response".into())
        );
        assert_eq!(
            type_of(pkg("std:net"), "Http_Error").map(|t| t.to_string()),
            Some("net.Http_Error".into())
        );
        assert_eq!(type_of(pkg("std:net"), "Response"), None);
        for (path, ty, shown) in [
            ("ai:claude", "Agent", "claude.Agent"),
            ("ai:claude", "Session", "claude.Session"),
            ("ai:codex", "Error", "codex.Error"),
        ] {
            assert_eq!(
                type_of(pkg(path), ty).map(|t| t.to_string()),
                Some(shown.into())
            );
        }
        // A call's reply is its result's value, so no agent package has a reply type.
        assert_eq!(type_of(pkg("ai:claude"), "Reply"), None);
        assert_eq!(type_of(pkg("ai:codex"), "Reply"), None);
    }

    #[test]
    fn a_path_names_a_package_or_says_why_not() {
        assert!(is_std_path("afkd") && is_std_path("core") && is_std_path("ai:claude"));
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
             std:bool, std:duration, std:json, std:io, std:os, std:re, std:math, std:csv, \
             std:net, std:path, std:str, std:rnd, std:fn, std:list, std:map, std:result, std:test"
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
            find("ai:codex", Span::default(), agents())
                .unwrap()
                .agent()
                .map(|d| d.kind.as_str()),
            Some("codex")
        );
        let gemini = find("ai:gemini", Span::default(), agents()).unwrap_err();
        assert_eq!(gemini.message, "unknown agent package \"ai:gemini\"");
        assert_eq!(
            gemini.labels[1].message,
            "the agent packages are ai:claude, ai:codex"
        );
        let near = find("ai:claud", Span::default(), agents()).unwrap_err();
        assert_eq!(near.labels[0].message, "did you mean import \"ai:claude\"?");
        let core = find("core:daemn", Span::default(), agents()).unwrap_err();
        assert_eq!(core.message, "unknown collection \"core\"");
        let fs = find("std:filesystem", Span::default(), agents()).unwrap_err();
        assert_eq!(
            fs.labels[0].message,
            "import one of the packages the note lists"
        );
        let near = find("svc:dialy", Span::default(), agents()).unwrap_err();
        assert_eq!(near.message, "unknown service package \"svc:dialy\"");
        assert_eq!(near.labels[0].message, "did you mean import \"svc:daily\"?");
        assert_eq!(
            near.labels[1].message,
            "the service packages are svc:interval, svc:daily, svc:hourly, \
             svc:monthly, svc:manual, svc:fswatch, svc:webhook"
        );
        let cron = find("svc:cron", Span::default(), agents()).unwrap_err();
        assert_eq!(
            cron.labels[0].message,
            "import one of the packages the note lists"
        );
        let acme = find("acme:x", Span::default(), agents()).unwrap_err();
        assert_eq!(acme.message, "unknown collection \"acme\"");
        assert_eq!(
            acme.labels[0].message,
            "the library comes from std, as in import \"std:fs\", service kinds from svc, \
             as in import \"svc:daily\", and agent kinds from ai, as in import \
             \"ai:claude\"; the runtime's own package is import \"afkd\""
        );
        assert_eq!(core.labels[0].message, acme.labels[0].message);
        assert_eq!(alias_for(pkg("ai:claude")), "claude_agent");
        assert_eq!(alias_for(pkg("std:fs")), "std_fs");
        assert_eq!(alias_for(pkg("svc:daily")), "std_daily");
    }

    #[test]
    fn an_unknown_package_named_for_one_packages_calls_hints_its_import() {
        let listed = find("std:gti", Span::default(), agents())
            .unwrap_err()
            .labels[1]
            .message
            .clone();
        let remove = find("std:remove", Span::default(), agents()).unwrap_err();
        assert_eq!(remove.message, "unknown std package \"std:remove\"");
        assert_eq!(
            remove.labels[0].message,
            "write import \"std:fs\" for fs.remove_file and fs.remove_dir"
        );
        assert_eq!(
            remove.labels[1].message, listed,
            "the note any unknown one has"
        );
        // A word that begins a package's calls is an exact match, so it wins over a path a
        // couple of edits away.
        assert_eq!(nearest("std:make", &paths(agents())), Some("std:math"));
        let make = find("std:make", Span::default(), agents()).unwrap_err();
        assert_eq!(
            make.labels[0].message,
            "write import \"std:fs\" for fs.make_dir"
        );
        // `from_` begins calls of four packages, so no one import is the fix.
        let from = find("std:from", Span::default(), agents()).unwrap_err();
        assert_eq!(
            from.labels[0].message,
            "import one of the packages the note lists"
        );
        // A call's whole name, `fs.glob`'s, is no word its calls begin with.
        let glob = find("std:glob", Span::default(), agents()).unwrap_err();
        assert_eq!(
            glob.labels[0].message,
            "import one of the packages the note lists"
        );
    }

    #[test]
    fn a_service_kind_imported_from_core_means_its_service_package() {
        for kind in [
            "interval", "daily", "hourly", "monthly", "manual", "fswatch", "webhook",
        ] {
            let package = moved_kind(&format!("core:{kind}")).unwrap();
            assert_eq!(package.path, format!("svc:{kind}"));
            let error = kind_moved(Span::default(), package, None);
            assert_eq!(error.message, "unknown collection \"core\"");
            assert_eq!(
                error.labels[0].message,
                format!("write import \"svc:{kind}\"")
            );
            assert!(imports_a_service_kind_from_core(&error));
            assert!(!needs_std_import(&error));
        }
        for path in [
            "core:fs",
            "std:fs",
            "core:schedule",
            "core:io",
            "svc:daily",
            "daily",
            "core:",
        ] {
            assert_eq!(moved_kind(path), None, "{path} is no moved kind");
        }
        let aliased = kind_moved(Span::default(), known("svc:daily"), Some("clock"));
        assert_eq!(
            aliased.labels[0].message,
            "write import \"svc:daily\" as clock"
        );
        let unknown = find("core:dialy", Span::default(), agents()).unwrap_err();
        assert_eq!(
            unknown.message, "unknown collection \"core\"",
            "the same headline"
        );
        assert!(!imports_a_service_kind_from_core(&unknown));
        // `core:schedule` imports the schedule kinds from `core`, so it is one too.
        let schedule = schedule_split(Span::default(), &["svc:daily"]);
        assert!(imports_a_service_kind_from_core(&schedule));
        assert!(!imports_the_library_from_core(&schedule));
    }

    #[test]
    fn a_library_package_imported_from_core_means_its_std_package() {
        for leaf in [
            "fs", "git", "env", "time", "int", "float", "bool", "duration", "json", "io", "os",
            "re", "math", "csv", "net", "path", "str", "rnd", "fn", "list", "map", "result",
        ] {
            let package = moved_std(&format!("core:{leaf}")).unwrap();
            assert_eq!(package.path, format!("std:{leaf}"));
            assert_eq!(package.binds, leaf);
            let error = std_moved(Span::default(), package, None);
            assert_eq!(error.message, "unknown collection \"core\"");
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
            let mut warning = error;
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
        let kind = kind_moved(Span::default(), known("svc:daily"), None);
        assert!(!imports_the_library_from_core(&kind));
        let unknown = find("std:gti", Span::default(), agents()).unwrap_err();
        assert!(!imports_the_library_from_core(&unknown));
        // `core:strconv` imports a library package from `core`, so it is one too.
        let strconv = strconv_gone(Span::default(), "core:strconv", &BTreeSet::new());
        assert_eq!(strconv.message, "unknown collection \"core\"");
        assert!(imports_the_library_from_core(&strconv));
        let unknown = find("core:hash", Span::default(), agents()).unwrap_err();
        assert!(
            !imports_the_library_from_core(&unknown),
            "a misspelt core path is none"
        );
    }

    #[test]
    fn core_and_core_daemon_are_an_unknown_collection_whose_hint_writes_afkd() {
        for path in ["core", "core:daemon"] {
            assert_eq!(moved_runtime(path), Some(known(RUNTIME)), "{path}");
            let error = runtime_moved(Span::default(), path, None);
            assert_eq!(error.message, "unknown collection \"core\"");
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
                "{path} is no path the loader reads as afkd"
            );
        }
        // The constructor is named apart, so the catalogue's count of sites passes over it.
        let error = Diagnostic::error;
        let unknown_core = || error(Span::default(), "unknown collection \"core\"");
        let rename = |old: &str, hint: &str| {
            let fix = StdFix::Rename {
                old: old.to_owned(),
                new: hint.to_owned(),
                path: RUNTIME,
                add_import: true,
            };
            std_fix_error(Span::default(), &fix)
        };
        for (diagnostic, retired) in [
            (rename("core.Run", "afkd.Run"), true),
            (rename("core.Process_Error", "afkd.Process_Error"), true),
            (error(Span::default(), "unknown name \"daemon\""), true),
            (unknown_core().hint("write import \"afkd\" as rt"), true),
            (unknown_core().hint("write import \"std:fs\""), false),
            (unknown_core(), false),
            (error(Span::default(), "unknown name \"fs\""), false),
            (rename("Process_Result", "afkd.Process_Result"), false),
            (
                error(Span::default(), "unknown type \"core.Agent\"").hint("a qualified type is …"),
                false,
            ),
        ] {
            assert_eq!(writes_core(&diagnostic), retired, "{diagnostic:?}");
        }
    }

    #[test]
    fn an_agent_kind_imported_from_vendor_means_its_agent_package() {
        for kind in ["claude", "codex"] {
            let package = moved_agent(&format!("vendor:{kind}"), agents()).unwrap();
            assert_eq!(package.path, format!("ai:{kind}"));
            let error = agent_moved(Span::default(), package, None);
            assert_eq!(error.message, "unknown collection \"vendor\"");
            assert_eq!(
                error.labels[0].message,
                format!("write import \"ai:{kind}\"")
            );
            assert!(writes_a_retired_agent_spelling(&error, agents()));
            assert!(!imports_a_service_kind_from_core(&error));
            assert!(!needs_std_import(&error));
        }
        for path in [
            "vendor:gemini",
            "ai:claude",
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
        assert_eq!(aliased.labels[0].message, "write import \"ai:codex\" as cx");
        // A path of it that names no kind is the same unknown collection, without the hint.
        let gemini = find("vendor:gemini", Span::default(), agents()).unwrap_err();
        assert_eq!(gemini.message, "unknown collection \"vendor\"");
        assert!(!writes_a_retired_agent_spelling(&gemini, agents()));
        // The other spellings the predicate reads, and none of their neighbours. The
        // constructor is named apart, so the catalogue's count of sites passes over it.
        let error = Diagnostic::error;
        for (message, retired) in [
            (crate::parser::REPLY_ARROW, true),
            ("an agent takes no reply type", true),
            ("claude.Agent takes no reply type", true),
            ("claude.Session takes no reply type", true),
            ("scribe.Agent takes no reply type", true),
            ("afkd.Run takes no type in brackets", false),
            ("an agent takes a reply type", false),
            ("a reply type is written in brackets", false),
            ("std package claude has no value \"session_open\"", true),
            ("std package cx has no value \"session_open\"", true),
            ("a local agent is made by a call: claude.agent(…)", true),
            (
                "a local agent is made by a call: kanban.fast_agent(…)",
                true,
            ),
            (
                "an agent declared with :: is a block: agent(claude) { … }",
                true,
            ),
            (
                "an agent declared with :: is a block: agent(kanban.fast) { … }",
                true,
            ),
            ("an agent is made by a call: claude.agent(…)", false),
            ("an agent declared with :: is a block", false),
            ("std package claude has no value \"sesion\"", false),
            ("std namespace fs has no member \"read\"", false),
            ("unknown agent package \"ai:gemini\"", false),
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
                path: "ai:claude",
                what: "agent kind claude".into()
            }
        );
        assert_eq!(none.agent_kind("claude", true), None, "a plugin wins");
        assert_eq!(none.agent_kind("gemini", false), None);
        assert_eq!(none.agent_kind("fs", false), None, "fs is no agent kind");

        let aliased = bindings(&[("ai:claude", "claude_agent"), ("ai:codex", "codex")]);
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
            Some(("ai:claude", "claude_agent"))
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
                "the ai:claude types are claude_agent.Agent, claude_agent.Session, \
                 claude_agent.Error, claude_agent.Effort"
                    .into()
            )
        );
        assert!(matches!(
            none.std_type(&["claude", "Session"]),
            StdType::Found(
                _,
                Some(StdFix::Import {
                    path: "ai:claude",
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
            ("svc:daily", "daily"),
            ("svc:interval", "every"),
            ("svc:webhook", "hook"),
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
                    path: "svc:hourly",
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
        assert_eq!(kinds.renamed_kind("webhook"), Some(("svc:webhook", "hook")));
        assert_eq!(
            kinds.renamed_kind("interval"),
            Some(("svc:interval", "every"))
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
    fn test_is_a_reserved_word_that_only_std_test_binds_by_its_name() {
        assert!(!shares_prelude_name("test"), "test is no prelude word");
        for name in ["int", "float", "test"] {
            assert!(binds_reserved_word(name), "{name}");
        }
        for name in ["fs", "str", "len", "sh", "queue"] {
            assert!(!binds_reserved_word(name), "{name}");
        }
        let none = bindings(&[]);
        let (ns, fix) = none.value_target("test").unwrap();
        assert_eq!(ns, "test");
        assert_eq!(fix.unwrap().key(), StdFixKey::Import("std:test"));
        let imported = bindings(&[("std:test", "test")]);
        assert_eq!(imported.value_target("test"), Some(("test", None)));
        assert_eq!(imported.namespace_target("test"), Some(("test", None)));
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
    fn strconv_is_an_unknown_package_whose_calls_hint_at_from_str() {
        for path in ["std:strconv", "core:strconv"] {
            assert!(gone(path), "{path}");
            assert_eq!(package(path, agents()), None, "{path} names no package");
            assert_eq!(moved_std(path), None, "{path} is no library package");
        }
        assert!(!gone("std:int") && !gone("strconv") && !gone("core:int"));
        assert_eq!(gone_call("parse_int"), Some("int"));
        assert_eq!(gone_call("parse_float"), Some("float"));
        assert_eq!(gone_call("Error"), None);
        let call = gone_call_error(Span::default(), "conv", "float");
        assert_eq!(call.message, "unknown name \"conv\"");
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
            let misspelt = find("std:strconf", Span::default(), agents()).unwrap_err();
            assert_eq!(error.message, "unknown std package \"std:strconv\"");
            assert_eq!(misspelt.message, "unknown std package \"std:strconf\"");
            assert_eq!(error.labels[0].message, hint, "{uses:?}");
        }
        let mut std = bindings(&[]);
        std.bind_gone("conv");
        assert!(std.is_gone("conv") && !std.is_gone("strconv"));
        assert_eq!(std.bound("conv"), None, "a gone import binds no package");
    }

    #[test]
    fn the_schedule_import_stands_for_the_kinds_written_bare() {
        let mut retired = bindings(&[("svc:manual", "manual"), ("svc:interval", "every")]);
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
            ["svc:daily", "svc:monthly"]
        );
        assert_eq!(
            retired.retired_imports(["fswatch", "every"]),
            [] as [&str; 0]
        );
        let split = schedule_split(Span::default(), &["svc:daily", "svc:monthly"]);
        assert_eq!(split.message, "unknown collection \"core\"");
        assert_eq!(
            split.labels[0].message,
            "write import \"svc:daily\"; import \"svc:monthly\""
        );
        assert_eq!(
            split.labels[1].message,
            "the schedule kinds' packages are svc:interval, svc:daily, svc:hourly, \
             svc:monthly, svc:manual"
        );
        assert_eq!(
            schedule_split(Span::default(), &[]).labels[0].message,
            "delete this import"
        );
    }

    #[test]
    fn types_resolve_through_their_import_or_need_it() {
        let none = bindings(&[]);
        let runtime = bindings(&[("afkd", "rt"), ("svc:webhook", "webhook")]);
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
            StdType::Unknown("write result[T, E], as in result[str, fs.Error]".into())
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
        assert_eq!(error.message, "unknown type \"core.Run\"");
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

    /// The field names the checker reads off a value of `ty`.
    fn checker_fields(ty: &Type) -> Vec<&'static str> {
        match ty {
            Type::Service => SERVICE_FIELDS.to_vec(),
            Type::Agent(kind) | Type::Session(kind) => agent_fields(kind),
            other => builtin_field(other, "").map_or_default(|(_, fields)| fields.to_vec()),
        }
    }

    #[test]
    fn every_std_type_documents_the_fields_and_values_the_checker_reads() {
        for package in all(agents()) {
            let docs = package.type_docs();
            let names: Vec<&str> = docs.iter().map(|doc| doc.name).collect();
            assert_eq!(names, package.types(), "{}'s types", package.path());
            for doc in &docs {
                let at = format!("{}.{}", package.binds(), doc.name);
                let ty = type_of(package, doc.name).unwrap_or_else(|| panic!("{at} is a type"));
                assert!(
                    !doc.description.is_empty() && !doc.description.contains('\n'),
                    "{at} has a one-line description"
                );
                let fields: Vec<&str> = doc.fields.iter().map(|field| field.name).collect();
                assert_eq!(fields, checker_fields(&ty), "{at}'s fields");
                let members: Vec<String> = match &ty {
                    Type::Enum(e) => e.members.clone(),
                    _ => Vec::new(),
                };
                let values: Vec<&str> = doc.values.iter().map(|value| value.name).collect();
                if package.agent().is_some() && doc.name == EFFORT_TYPE {
                    assert!(values.is_empty(), "{at}'s values are the manifest's words");
                    assert_eq!(doc.words, members, "{at}'s words");
                    assert!(!members.is_empty(), "{at} has words");
                } else {
                    assert_eq!(values, members, "{at}'s values");
                    assert!(doc.words.is_empty(), "{at} has no words");
                }
                for described in doc.fields.iter().chain(&doc.values) {
                    assert!(
                        !described.description.is_empty() && !described.description.contains('\n'),
                        "{at}.{} has a one-line description",
                        described.name
                    );
                }
            }
        }
    }

    #[test]
    fn a_std_enum_is_described_as_a_user_s_is() {
        let weekday = EnumType::weekday();
        let text = std_enum_description(&weekday, agents()).expect("time.Weekday is described");
        let doc = &pkg("std:time").type_docs()[1];
        assert_eq!(doc.name, "Weekday");
        let lines: Vec<String> = doc
            .values
            .iter()
            .map(|value| format!("{}: {}", value.name, value.description))
            .collect();
        assert_eq!(text, format!("{}\n\n{}", doc.description, lines.join("\n")));
        assert!(text.contains("\nMon: Monday.\n") && text.ends_with("\nSun: Sunday."));

        let priority =
            std_enum_description(&EnumType::priority(), agents()).expect("afkd.Priority");
        assert!(priority.starts_with("A level a service takes on a queue's lane"));
        assert!(priority.contains("\n\nLow: ") && priority.contains("\nNormal: "));
        assert!(priority.contains("\nHigh: "));

        let Some(Type::Enum(effort)) = type_of(pkg("ai:claude"), EFFORT_TYPE) else {
            panic!("claude.Effort is an enum");
        };
        let effort = std_enum_description(&effort, agents()).expect("claude.Effort");
        assert_eq!(
            effort,
            pkg("ai:claude")
                .type_docs()
                .last()
                .expect("Effort")
                .description,
            "its own text only: its values are the manifest's words"
        );

        let plugin = EnumType {
            name: Some(("kanban".to_owned(), "kanban.Level".to_owned())),
            local: None,
            members: vec!["Low".to_owned(), "High".to_owned()],
            carries: false,
        };
        assert_eq!(std_enum_description(&plugin, agents()), None);
        let user = EnumType {
            name: Some(("main".to_owned(), "Level".to_owned())),
            ..plugin
        };
        assert_eq!(std_enum_description(&user, agents()), None);
    }

    #[test]
    fn a_missing_import_is_an_error_carrying_the_note_the_gate_reads() {
        let fix = StdFix::Import {
            path: "svc:daily",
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
