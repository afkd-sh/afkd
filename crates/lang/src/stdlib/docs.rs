//! A std package's entries for `afkd doc`: its functions and its types, worded from the same
//! tables the lexicon prints, so the command, the lexicon and the reference say one thing.

use std::fmt::Write as _;

use super::lexicon::written;
use super::{agent_fns, StdFn, FUNCTIONS};
use crate::collection::{PackageRef, TypeDoc};
use crate::pkgdoc::EntryDoc;

/// The entries of std package `package`: its functions, in the order of [`FUNCTIONS`] (an
/// `ai` package's, in the order its kind gives them), then its types.
pub(crate) fn package_entries(package: PackageRef) -> Vec<EntryDoc> {
    let functions: Vec<StdFn> = match package.agent() {
        Some(decl) => agent_fns(decl),
        None => FUNCTIONS
            .iter()
            .filter(|f| f.ns == Some(package.binds()))
            .copied()
            .collect(),
    };
    let mut entries: Vec<EntryDoc> = functions.iter().map(function_entry).collect();
    entries.extend(
        package
            .type_docs()
            .iter()
            .map(|doc| type_entry(package.binds(), doc)),
    );
    entries
}

/// A function's entry: its signature and what it does, then its parameters, what it returns,
/// the type of its error and what that reports, and the faults that fail the run, each as the
/// lexicon words them.
fn function_entry(f: &StdFn) -> EntryDoc {
    let signature = written(f);
    let mut full = format!("{signature}\n\n{}\n", f.description);
    if !f.params.is_empty() {
        full.push_str("\nParameters:\n");
        for p in f.params {
            let _ = writeln!(full, "  {}: {}", p.name, p.description);
        }
    }
    let _ = write!(full, "\nReturns: {}\n", f.returns);
    if let Some(error) = f.error {
        let _ = write!(full, "\nErrors: `{}`: {}\n", error.ty(), f.error_messages);
    }
    let faults = f.fault_messages();
    if !faults.is_empty() {
        full.push_str("\nFaults:\n");
        for fault in faults {
            let _ = writeln!(full, "  `{fault}`");
        }
    }
    EntryDoc {
        name: f.name.to_owned(),
        signature,
        summary: Some(f.description.to_owned()),
        full,
    }
}

/// A type's entry: `<binds>.<Type>`, then ` :: enum` for one with values or words, else
/// ` :: struct` for one with fields; its description, then its fields and its values.
fn type_entry(binds: &str, doc: &TypeDoc) -> EntryDoc {
    let shape = if !doc.values.is_empty() || !doc.words.is_empty() {
        " :: enum"
    } else if !doc.fields.is_empty() {
        " :: struct"
    } else {
        ""
    };
    let signature = format!("{binds}.{}{shape}", doc.name);
    let mut full = format!("{signature}\n\n{}\n", doc.description);
    if !doc.fields.is_empty() {
        full.push_str("\nFields:\n");
        for field in &doc.fields {
            let _ = writeln!(full, "  {}: {}", field.name, field.description);
        }
    }
    if !doc.values.is_empty() {
        full.push_str("\nValues:\n");
        for value in &doc.values {
            let _ = writeln!(full, "  {}: {}", value.name, value.description);
        }
    }
    if !doc.words.is_empty() {
        let words: Vec<String> = doc.words.iter().map(|word| format!("`{word}`")).collect();
        let _ = write!(full, "\nValues: {}\n", words.join(", "));
    }
    EntryDoc {
        name: doc.name.to_owned(),
        signature,
        summary: Some(doc.description.to_owned()),
        full,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection;

    /// The reference's §14, from its heading to §15's.
    fn reference_14() -> &'static str {
        let reference = include_str!("../../../../docs/language/reference.md");
        let start = reference
            .find("\n## 14. ")
            .expect("the reference has a §14");
        let end = reference[start..]
            .find("\n## 15. ")
            .expect("the reference has a §15");
        &reference[start..start + end]
    }

    fn entries_of(binds: &str) -> Vec<EntryDoc> {
        let package = collection::all(crate::agent::fixture())
            .find(|p| p.binds() == binds)
            .expect("a package");
        package_entries(package)
    }

    #[test]
    fn a_function_entry_is_its_signature_description_parameters_and_returns() {
        let map = entries_of("list")
            .into_iter()
            .find(|entry| entry.name == "map")
            .expect("list.map");
        assert_eq!(
            map.signature,
            "list.map(xs: list[T], f: proc(x: T) -> U) -> list[U]"
        );
        let summary = map.summary.as_deref().unwrap_or_default();
        assert_ne!(summary, "");
        assert!(
            map.full.starts_with(&format!(
                "{}\n\n{summary}\n\nParameters:\n  xs: ",
                map.signature
            )),
            "{}",
            map.full
        );
        assert!(map.full.contains("\n  f: "), "{}", map.full);
        assert!(map.full.contains("\nReturns: "), "{}", map.full);
        assert!(map.full.contains("\nFaults:\n  `"), "{}", map.full);
        assert!(!map.full.contains("Errors:"), "{}", map.full);
    }

    /// The text a load error about a call writes under it is the entry's signature, for every
    /// function of every package, so the error and `afkd doc` print one datum.
    #[test]
    fn every_function_signature_is_written_as_its_entry_is() {
        let agents = crate::agent::fixture();
        let fns = FUNCTIONS
            .iter()
            .copied()
            .chain(agents.iter().flat_map(agent_fns));
        let mut count = 0;
        for f in fns {
            assert_eq!(
                f.signature().written,
                Some(function_entry(&f).signature),
                "{}",
                f.qualified()
            );
            count += 1;
        }
        assert!(count > FUNCTIONS.len());
    }

    #[test]
    fn a_fallible_function_entry_names_its_error() {
        let read = entries_of("fs")
            .into_iter()
            .find(|entry| entry.name == "read_file")
            .expect("fs.read_file");
        assert!(
            read.full.contains("\nErrors: `fs.Error`: "),
            "{}",
            read.full
        );
    }

    #[test]
    fn a_type_entry_is_an_enum_or_a_struct_by_what_it_holds() {
        let fs = entries_of("fs");
        let signatures: Vec<&str> = fs.iter().map(|e| e.signature.as_str()).collect();
        assert!(signatures.contains(&"fs.Error :: struct"), "{signatures:?}");
        assert!(signatures.contains(&"fs.Stat :: struct"), "{signatures:?}");
        let stat = fs.iter().find(|e| e.name == "Stat").expect("fs.Stat");
        assert!(stat.full.contains("\nFields:\n  size: "), "{}", stat.full);
        let time = entries_of("time");
        let weekday = time.iter().find(|e| e.name == "Weekday").expect("Weekday");
        assert_eq!(weekday.signature, "time.Weekday :: enum");
        assert!(
            weekday.full.contains("\nValues:\n  Mon: Monday.\n"),
            "{}",
            weekday.full
        );
        let plain = time.iter().find(|e| e.name == "Time").expect("time.Time");
        assert_eq!(plain.signature, "time.Time");
        let effort = entries_of("claude")
            .into_iter()
            .find(|e| e.name == "Effort")
            .expect("claude.Effort");
        assert_eq!(effort.signature, "claude.Effort :: enum");
        assert!(effort.full.contains("\nValues: `Low`, "), "{}", effort.full);
    }

    #[test]
    fn every_entry_of_every_package_has_a_summary() {
        for package in collection::all(crate::agent::fixture()) {
            for entry in package_entries(package) {
                assert!(
                    entry
                        .summary
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()),
                    "{} has no summary",
                    entry.signature
                );
                assert!(
                    entry.full.starts_with(&entry.signature),
                    "{}",
                    entry.signature
                );
            }
        }
    }

    /// Each package's functions come in the order §14 lists them, by where each `written`
    /// signature stands in it.
    #[test]
    fn every_package_s_functions_come_in_the_references_order() {
        let reference = reference_14();
        let mut out_of_order = Vec::new();
        for package in collection::all(crate::agent::fixture()) {
            let functions: Vec<StdFn> = match package.agent() {
                Some(decl) => agent_fns(decl),
                None => FUNCTIONS
                    .iter()
                    .filter(|f| f.ns == Some(package.binds()))
                    .copied()
                    .collect(),
            };
            let mut last = 0;
            for f in &functions {
                let at = reference
                    .find(&format!("`{}`", written(f)))
                    .unwrap_or_else(|| panic!("§14 has no {}", written(f)));
                if at < last {
                    out_of_order.push(f.qualified());
                }
                last = last.max(at);
            }
        }
        assert_eq!(
            out_of_order,
            Vec::<String>::new(),
            "functions out of §14's order"
        );
    }
}
