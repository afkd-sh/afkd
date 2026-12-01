//! The config's own packages for `afkd doc`: each top-level declaration of every loaded
//! package, written as the source writes it, with the `///` text above it (reference §1.2).
//! A signature is cut from the source text by the spans of the syntax tree, so it reads as the
//! author wrote it, and a constant's type and value are what the checker and the resolver
//! found.

use std::fmt::Write as _;

use super::{short_of, EntryDoc, PackageDoc};
use crate::ast::{doc_text, Decl, DeclValue, DefKind, Item};
use crate::check::Checked;
use crate::diag::Span;
use crate::doc::proc_description;
use crate::package::{PackageOrigin, Program};
use crate::resolve::Resolved;
use crate::schema::Secrets;
use crate::Value;

/// What a secret is shown as (reference §13.3).
const MASKED: &str = "***";

/// `text` with each of `secrets` written as `***`, in the way it is written plain and the
/// way a `str` value is quoted, longest first so one that holds another is masked whole.
fn masked(text: String, secrets: &Secrets) -> String {
    let mut found: Vec<&str> = secrets.iter().collect();
    found.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    let mut text = text;
    for secret in found {
        let quoted = Value::Str(secret.to_owned()).to_string();
        let escaped = quoted
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(secret);
        text = text.replace(escaped, MASKED).replace(secret, MASKED);
    }
    text
}

/// The package of each loaded package of `program`: `main` first, then the others by name. A
/// package is named by the key it has in the program, or, for a conf pack, by the install
/// name; each entry is a top-level declaration, in file order and then source order, written
/// after the package's short name outside `main`. A value shown writes each of `secrets`,
/// the texts the plugin structs' `secret` fields hold, as `***`.
pub(crate) fn config_packages(
    program: &Program,
    resolved: &Resolved<'_>,
    checked: &Checked,
    secrets: &Secrets,
) -> Vec<PackageDoc> {
    let main = program.packages.get_key_value("main");
    let others = program.packages.iter().filter(|(key, _)| *key != "main");
    main.into_iter()
        .chain(others)
        .map(|(key, package)| {
            let path = match &package.origin {
                PackageOrigin::ConfPack { plugin } => plugin.clone(),
                PackageOrigin::Tree => package.name.clone(),
            };
            let short = short_of(&path).to_owned();
            let qualifier = if key == "main" {
                String::new()
            } else {
                format!("{short}.")
            };
            let mut entries = Vec::new();
            for file in package.files.iter().filter(|file| !file.test) {
                let source = program.source(file.id).text();
                let cx = Cx {
                    source,
                    qualifier: &qualifier,
                    package: key,
                    resolved,
                    checked,
                    secrets,
                };
                for item in &file.ast.items {
                    if let Item::Decl(decl) = item {
                        entries.push(cx.entry(decl));
                    }
                }
            }
            PackageDoc {
                path,
                short,
                entries,
            }
        })
        .collect()
}

/// What an entry is cut from: the file's text, the package's qualifier and what the
/// resolver and the checker found of its names.
struct Cx<'a, 'p> {
    source: &'a str,
    qualifier: &'a str,
    package: &'a str,
    resolved: &'a Resolved<'p>,
    checked: &'a Checked,
    secrets: &'a Secrets,
}

/// `text` with each run of white space, a line break and the indentation after it included,
/// written as one space.
fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text`'s lines, each indented by `by` spaces.
fn indented(text: &str, by: usize) -> String {
    let pad = " ".repeat(by);
    text.lines()
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("{pad}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl Cx<'_, '_> {
    /// The source text of `span`, on one line.
    fn text(&self, span: Span) -> String {
        flat(self.source.get(span.start..span.end).unwrap_or_default())
    }

    /// `[T, U]` for a declaration that takes type parameters, else nothing.
    fn type_params(decl: &Decl) -> String {
        let params = decl.type_params();
        if params.is_empty() {
            String::new()
        } else {
            let names: Vec<&str> = params.iter().map(|p| p.name.as_str()).collect();
            format!("[{}]", names.join(", "))
        }
    }

    /// All the `///` lines above `decl`, joined with line breaks.
    fn whole_doc(decl: &Decl) -> String {
        let lines: Vec<&str> = decl.trivia.doc_lines().iter().map(doc_text).collect();
        lines.join("\n").trim().to_owned()
    }

    /// `decl`'s entry.
    fn entry(&self, decl: &Decl) -> EntryDoc {
        let name = &decl.name.name;
        let q = self.qualifier;
        let described = |text: &str| {
            if text.is_empty() {
                String::new()
            } else {
                format!("\n\n{text}")
            }
        };
        let (signature, summary, full) = match &decl.value {
            DeclValue::Proc(proc) => {
                let params: Vec<String> = proc.params.iter().map(|p| self.text(p.span)).collect();
                let rets: Vec<String> = proc.rets.iter().map(|ty| self.text(ty.span)).collect();
                let ret = if rets.is_empty() {
                    String::new()
                } else {
                    format!(" -> {}", rets.join(", "))
                };
                let signature = format!(
                    "{q}{name}{}({}){ret}",
                    Self::type_params(decl),
                    params.join(", ")
                );
                let full = format!("{signature}{}", described(&Self::whole_doc(decl)));
                (signature, proc_description(&decl.trivia), full)
            }
            DeclValue::Struct(structure) => {
                let signature = format!("{q}{name}{} :: struct", Self::type_params(decl));
                let mut full = format!(
                    "{signature}{}",
                    described(decl.description.as_deref().unwrap_or_default())
                );
                full.push_str("\n\nFields:");
                for field in &structure.fields {
                    full.push_str("\n  ");
                    full.push_str(&field.name.name);
                    match (&field.ty, &field.default) {
                        (Some(ty), Some(default)) => {
                            let _ = write!(
                                full,
                                ": {} = {}",
                                self.text(ty.span),
                                self.text(default.span)
                            );
                        }
                        (Some(ty), None) => {
                            let _ = write!(full, ": {}", self.text(ty.span));
                        }
                        (None, Some(default)) => {
                            let _ = write!(full, " := {}", self.text(default.span));
                        }
                        (None, None) => {}
                    }
                    if let Some(doc) = &field.description {
                        full.push('\n');
                        full.push_str(&indented(doc, 4));
                    }
                }
                (signature, decl.description.clone(), full)
            }
            DeclValue::Enum(members) => {
                let signature = format!("{q}{name} :: enum");
                let mut full = format!(
                    "{signature}{}",
                    described(decl.description.as_deref().unwrap_or_default())
                );
                full.push_str("\n\nMembers:");
                for member in &members.members {
                    full.push_str("\n  ");
                    full.push_str(&self.text(member.span));
                    if let Some(doc) = &member.description {
                        full.push('\n');
                        full.push_str(&indented(doc, 4));
                    }
                }
                (signature, decl.description.clone(), full)
            }
            DeclValue::Alias(alias) => {
                let signature = format!(
                    "{q}{name}{} :: {}",
                    Self::type_params(decl),
                    self.text(alias.ty.span)
                );
                let full = format!(
                    "{signature}{}",
                    described(decl.description.as_deref().unwrap_or_default())
                );
                (signature, decl.description.clone(), full)
            }
            DeclValue::Const(_) | DeclValue::StructBody(_) => {
                let signature = match self
                    .checked
                    .const_types
                    .get(&(self.package.to_owned(), name.clone()))
                {
                    Some(ty) => format!("{q}{name}: {ty}"),
                    None => format!("{q}{name}"),
                };
                let value = self
                    .resolved
                    .packages
                    .get(self.package)
                    .and_then(|names| names.names.get(name))
                    .and_then(|declared| declared.value.as_ref());
                let head = match value {
                    Some(value) => {
                        format!("{signature} = {}", masked(value.to_string(), self.secrets))
                    }
                    None => signature.clone(),
                };
                let full = format!(
                    "{head}{}",
                    described(decl.description.as_deref().unwrap_or_default())
                );
                (signature, decl.description.clone(), full)
            }
            DeclValue::Def(def) => {
                let mut kind = def.kind.as_str().to_owned();
                if let Some(arg) = &def.arg {
                    kind = format!("{kind}({})", self.text(arg.span));
                }
                if def.kind == DefKind::Agent {
                    if let Some(ret) = &def.ret {
                        kind = format!("{kind} -> {}", self.text(ret.span));
                    }
                }
                let signature = format!("{q}{name} :: {kind}");
                let full = format!(
                    "{signature}{}",
                    described(decl.description.as_deref().unwrap_or_default())
                );
                (signature, decl.description.clone(), full)
            }
        };
        EntryDoc {
            name: name.clone(),
            signature,
            summary: summary.filter(|text| !text.trim().is_empty()),
            full,
        }
    }
}
