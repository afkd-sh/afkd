//! What `afkd doc` shows: each package's names, one entry apiece, and the text that looks
//! one up. A package is named by its whole name, the one it is imported by (`std:list`,
//! `@afkd/linear`, `harbor/webapp`), or by its short name, the part after the `:` or the last
//! `/`, when no other package has it. Every entry's text comes from the tables the reference
//! and the lexicon are held to ([`std_packages`]), the plugins' manifests
//! ([`plugin_packages`]) and the config's own `///` descriptions ([`config_packages`]).

use std::fmt;

use crate::agent::AgentDecl;
use crate::collection;
use crate::suggest::find_name;

pub(crate) use config::{config_packages, proc_signature, qualifier};
pub use plugin::plugin_packages;
pub(crate) use plugin::{action_signature, withable_signature};

mod config;
mod kinds;
mod plugin;

/// One package and the names it declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageDoc {
    /// The whole name, how it is imported: `afkd`, `std:list`, `@afkd/linear`, `harbor/webapp`,
    /// `main`.
    pub path: String,
    /// The part of the whole name after the `:` or the last `/`.
    pub short: String,
    /// What it declares, in the order it is listed.
    pub entries: Vec<EntryDoc>,
}

/// One name a package declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryDoc {
    /// The name `afkd doc PACKAGE NAME` looks it up by: `map`, `Stat`, `hourly`.
    pub name: String,
    /// How it is written in code, qualified outside `main`: `list.map(xs: list[T], …)`.
    pub signature: String,
    /// What it is, in words: `None` where nothing says, a plugin's.
    pub summary: Option<String>,
    /// All of it, as `afkd doc PACKAGE NAME` prints it, its signature first.
    pub full: String,
}

/// Why a lookup found nothing, or more than one thing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocError {
    /// No package has the name asked for.
    NoPackage {
        /// What was asked for.
        asked: String,
        /// The nearest package, by the name the list below writes it.
        near: Option<String>,
        /// Each package, by its short name where that is its alone, else its whole one.
        packages: Vec<String>,
    },
    /// The short name asked for is the short name of more than one package.
    Ambiguous {
        /// The short name.
        short: String,
        /// The whole name of each package that has it.
        paths: Vec<String>,
    },
    /// The package declares no such name.
    NoName {
        /// The package, by the name the list of packages writes it.
        package: String,
        /// What was asked for.
        asked: String,
        /// The nearest name the package declares.
        near: Option<String>,
        /// Each name it declares, in order.
        names: Vec<String>,
    },
}

impl fmt::Display for DocError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPackage {
                asked,
                near,
                packages,
            } => {
                write!(f, "no package {asked}")?;
                if let Some(near) = near {
                    write!(f, ", did you mean {near}")?;
                }
                write!(f, "\nthe packages are {}", packages.join(", "))
            }
            Self::Ambiguous { short, paths } => {
                write!(
                    f,
                    "{short} names more than one package: {}",
                    paths.join(", ")
                )
            }
            Self::NoName {
                package,
                asked,
                near,
                names,
            } => {
                write!(f, "{package} has no {asked}")?;
                if let Some(near) = near {
                    write!(f, ", did you mean {near}")?;
                }
                if names.is_empty() {
                    write!(f, "\n{package} declares nothing")
                } else {
                    write!(f, "\n{package} declares {}", names.join(", "))
                }
            }
        }
    }
}

impl std::error::Error for DocError {}

/// The part of a whole package name after its `:` or its last `/`: `list` of `std:list`,
/// `webapp` of `harbor/webapp`, `linear` of `@afkd/linear`.
pub(crate) fn short_of(path: &str) -> &str {
    path.rsplit([':', '/']).next().unwrap_or(path)
}

/// Every std package, in the order of [`collection::all`], `afkd` first, for a load that
/// declares the agent kinds `agents`: each service kind's package starts with the kind's own
/// entry, then come the package's functions and its types.
#[must_use]
pub fn std_packages(agents: &'static [AgentDecl]) -> Vec<PackageDoc> {
    collection::all(agents)
        .map(|package| {
            let path = package.path();
            let mut entries: Vec<EntryDoc> = package
                .kind()
                .and_then(kinds::kind_entry)
                .into_iter()
                .collect();
            entries.extend(crate::stdlib::docs::package_entries(package));
            PackageDoc {
                path: path.to_owned(),
                short: short_of(path).to_owned(),
                entries,
            }
        })
        .collect()
}

/// `package`'s entries as the list form prints them: each entry's signature, then the first
/// line of its summary under it, indented four spaces; no second line for an entry with no
/// summary.
#[must_use]
pub fn render_package(package: &PackageDoc) -> String {
    let mut out = String::new();
    for entry in &package.entries {
        out.push_str(&entry.signature);
        out.push('\n');
        if let Some(line) = entry
            .summary
            .as_deref()
            .and_then(|text| text.lines().next())
        {
            out.push_str("    ");
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// The name `package` goes by in a message among `packages`: its short name when no other
/// package has it, else its whole one.
fn shown<'a>(packages: &'a [PackageDoc], package: &'a PackageDoc) -> &'a str {
    if packages.iter().filter(|p| p.short == package.short).count() == 1 {
        &package.short
    } else {
        &package.path
    }
}

/// The package named `asked`: the one whose whole name it is, else the one package whose
/// short name it is.
fn resolve<'a>(packages: &'a [PackageDoc], asked: &str) -> Result<&'a PackageDoc, DocError> {
    if let Some(exact) = packages.iter().find(|p| p.path == asked) {
        return Ok(exact);
    }
    let same: Vec<&PackageDoc> = packages.iter().filter(|p| p.short == asked).collect();
    match same.as_slice() {
        [one] => Ok(one),
        [] => {
            let names: Vec<&str> = packages.iter().map(|p| shown(packages, p)).collect();
            Err(DocError::NoPackage {
                asked: asked.to_owned(),
                near: find_name(asked, &names).map(str::to_owned),
                packages: names.into_iter().map(str::to_owned).collect(),
            })
        }
        many => Err(DocError::Ambiguous {
            short: asked.to_owned(),
            paths: many.iter().map(|p| p.path.clone()).collect(),
        }),
    }
}

/// What `afkd doc package [name]` prints: the package's [`render_package`], or, for a
/// `name`, each entry of it by that name in full. The package is named by its whole name, or
/// by a short name that one package has; the name by what the entry is called, also written
/// after the package as a call writes it, `list.map`.
///
/// # Errors
///
/// [`DocError`] for a package no one has, a short name two packages have, or a name the
/// package does not declare.
pub fn lookup(
    packages: &[PackageDoc],
    package: &str,
    name: Option<&str>,
) -> Result<String, DocError> {
    let found = resolve(packages, package)?;
    let Some(name) = name else {
        return Ok(render_package(found));
    };
    let bare = name
        .strip_prefix(found.short.as_str())
        .and_then(|rest| rest.strip_prefix('.'))
        .unwrap_or(name);
    let hits: Vec<&str> = found
        .entries
        .iter()
        .filter(|entry| entry.name == name || entry.name == bare)
        .map(|entry| entry.full.as_str())
        .collect();
    if hits.is_empty() {
        let mut names: Vec<&str> = Vec::new();
        for entry in &found.entries {
            if !names.contains(&entry.name.as_str()) {
                names.push(&entry.name);
            }
        }
        return Err(DocError::NoName {
            package: shown(packages, found).to_owned(),
            asked: name.to_owned(),
            near: find_name(bare, &names).map(str::to_owned),
            names: names.into_iter().map(str::to_owned).collect(),
        });
    }
    Ok(hits.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, signature: &str, summary: Option<&str>, full: &str) -> EntryDoc {
        EntryDoc {
            name: name.to_owned(),
            signature: signature.to_owned(),
            summary: summary.map(str::to_owned),
            full: full.to_owned(),
        }
    }

    fn package(path: &str, entries: Vec<EntryDoc>) -> PackageDoc {
        PackageDoc {
            path: path.to_owned(),
            short: short_of(path).to_owned(),
            entries,
        }
    }

    /// `std:list`, `svc:manual`, a plugin `@afkd/linear`, and two packages whose short
    /// name `shared` is the same.
    fn packages() -> Vec<PackageDoc> {
        vec![
            package(
                "std:list",
                vec![
                    entry(
                        "push",
                        "list.push(mut xs: list[T], x: T)",
                        Some("Adds `x` at the end of the caller's `xs`.\nIt grows `xs`."),
                        "list.push(mut xs: list[T], x: T)\n\nAdds `x` at the end of the caller's `xs`.\nIt grows `xs`.",
                    ),
                    entry(
                        "map",
                        "list.map(xs: list[T], f: proc(x: T) -> U) -> list[U]",
                        Some("Gives `f`'s value for each item — 日本語 — of `xs`."),
                        "list.map(xs: list[T], f: proc(x: T) -> U) -> list[U]\n\nfull map",
                    ),
                    entry("all", "list.all(xs, test) -> bool", None, "list.all(…)"),
                ],
            ),
            package(
                "svc:manual",
                vec![entry(
                    "manual",
                    "service(manual)",
                    Some("only when asked"),
                    "service(manual)\n\nonly when asked",
                )],
            ),
            package("@afkd/linear", Vec::new()),
            package("harbor/shared", Vec::new()),
            package("ops/shared", Vec::new()),
        ]
    }

    #[test]
    fn short_names_are_the_part_after_the_colon_or_the_last_slash() {
        assert_eq!(short_of("afkd"), "afkd");
        assert_eq!(short_of("std:list"), "list");
        assert_eq!(short_of("ai:claude"), "claude");
        assert_eq!(short_of("@afkd/linear"), "linear");
        assert_eq!(short_of("harbor/webapp"), "webapp");
        assert_eq!(short_of("main"), "main");
    }

    #[test]
    fn a_package_lists_each_signature_with_its_first_doc_line_under_it() {
        let all = packages();
        assert_eq!(
            render_package(&all[0]),
            "list.push(mut xs: list[T], x: T)\n    Adds `x` at the end of the caller's `xs`.\n\
             list.map(xs: list[T], f: proc(x: T) -> U) -> list[U]\n    \
             Gives `f`'s value for each item — 日本語 — of `xs`.\n\
             list.all(xs, test) -> bool\n"
        );
        assert_eq!(render_package(&all[2]), "");
    }

    #[test]
    fn a_package_is_found_by_its_whole_name_or_a_short_name_only_it_has() {
        let all = packages();
        let listed = render_package(&all[0]);
        assert_eq!(lookup(&all, "std:list", None), Ok(listed.clone()));
        assert_eq!(lookup(&all, "list", None), Ok(listed));
        assert_eq!(
            lookup(&all, "manual", None),
            Ok("service(manual)\n    only when asked\n".to_owned())
        );
        assert_eq!(lookup(&all, "@afkd/linear", None), Ok(String::new()));
        assert_eq!(lookup(&all, "linear", None), Ok(String::new()));
        // A whole name is found even where another package's short name is the same.
        assert_eq!(lookup(&all, "harbor/shared", None), Ok(String::new()));
    }

    #[test]
    fn a_name_is_looked_up_in_full() {
        let all = packages();
        assert_eq!(
            lookup(&all, "list", Some("map")),
            Ok("list.map(xs: list[T], f: proc(x: T) -> U) -> list[U]\n\nfull map".to_owned())
        );
        assert_eq!(
            lookup(&all, "std:list", Some("list.map")),
            lookup(&all, "list", Some("map"))
        );
        assert_eq!(
            lookup(&all, "list", Some("push")),
            Ok(
                "list.push(mut xs: list[T], x: T)\n\nAdds `x` at the end of the caller's `xs`.\n\
                It grows `xs`."
                    .to_owned()
            )
        );
    }

    #[test]
    fn a_short_name_two_packages_share_is_ambiguous() {
        let err = lookup(&packages(), "shared", None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "shared names more than one package: harbor/shared, ops/shared"
        );
        assert!(matches!(err, DocError::Ambiguous { .. }));
    }

    #[test]
    fn an_unknown_package_names_the_nearest_and_lists_them_all() {
        let err = lookup(&packages(), "lsit", None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "no package lsit, did you mean list\n\
             the packages are list, manual, linear, harbor/shared, ops/shared"
        );
        let err = lookup(&packages(), "xyzzy", Some("map")).unwrap_err();
        assert_eq!(
            err.to_string(),
            "no package xyzzy\n\
             the packages are list, manual, linear, harbor/shared, ops/shared"
        );
    }

    #[test]
    fn the_std_packages_are_listed_afkd_first_each_with_a_summary_per_entry() {
        let all = std_packages(crate::agent::fixture());
        let paths: Vec<&str> = all.iter().map(|p| p.path.as_str()).collect();
        let expected: Vec<&str> = collection::all(crate::agent::fixture())
            .map(collection::PackageRef::path)
            .collect();
        assert_eq!(paths, expected);
        assert_eq!(
            (all[0].path.as_str(), all[0].short.as_str()),
            ("afkd", "afkd")
        );
        let short = |path: &str| {
            all.iter()
                .find(|p| p.path == path)
                .map(|p| p.short.clone())
                .expect("a package")
        };
        assert_eq!(short("std:list"), "list");
        assert_eq!(short("svc:manual"), "manual");
        assert_eq!(short("ai:claude"), "claude");
        // No two std packages share a short name, so each is found by it.
        for package in &all {
            assert_eq!(
                all.iter().filter(|p| p.short == package.short).count(),
                1,
                "{}",
                package.path
            );
            for entry in &package.entries {
                assert!(
                    entry
                        .summary
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()),
                    "{}: {} has no summary",
                    package.path,
                    entry.signature
                );
            }
        }
        // A service kind's package starts with its kind.
        let manual = all
            .iter()
            .find(|p| p.path == "svc:manual")
            .expect("svc:manual");
        assert_eq!(manual.entries[0].signature, "service(manual)");
        assert_eq!(
            manual.entries[0].summary.as_deref(),
            Some("only when asked")
        );
        let list = lookup(&all, "list", None).expect("a package");
        assert!(
            list.contains("list.push(mut xs: list[T], x: T)\n    "),
            "{list}"
        );
    }

    #[test]
    fn an_unknown_name_names_the_nearest_and_lists_the_package_s_names() {
        let all = packages();
        assert_eq!(
            lookup(&all, "list", Some("map_all"))
                .unwrap_err()
                .to_string(),
            "list has no map_all, did you mean map\nlist declares push, map, all"
        );
        assert_eq!(
            lookup(&all, "std:list", Some("日本"))
                .unwrap_err()
                .to_string(),
            "list has no 日本\nlist declares push, map, all"
        );
        assert_eq!(
            lookup(&all, "linear", Some("x")).unwrap_err().to_string(),
            "linear has no x\nlinear declares nothing"
        );
        // A package that shares its short name is written whole.
        assert_eq!(
            lookup(&all, "ops/shared", Some("x"))
                .unwrap_err()
                .to_string(),
            "ops/shared has no x\nops/shared declares nothing"
        );
    }
}
