//! A signature is written as the reference's §14 writes it, so the page and the reference
//! read the same; a test holds them to it.

use std::fmt::Write as _;

use super::{StdFn, StdParam, StdTy, FUNCTIONS};
use crate::collection::{StdPackage, PACKAGES};
use crate::types::{show_types, ParamTy, Type};

/// The page's title and its opening prose, which the site lifts into the page's frontmatter.
const INTRO: &str = "# Standard library

Every function of afkd's standard library, package by package, with the signature the checker \
binds a call against and what it does. This page is generated from the checker's own table when \
the site is built.

In a signature, `~` marks a named-only parameter and a default is written as a parameter's is. \
A § number is a section of the [language reference](reference.md#14-standard-library), which says \
how each function behaves in full.
";

/// The lexicon of the standard library as one markdown page: the prelude, then every std
/// package in the collections' order, each with a table of its functions' signatures and
/// descriptions.
///
/// # Errors
///
/// A one-line message naming every function whose description is empty, spans lines or holds
/// a `|`, which would break its table row; or every function whose namespace no package binds,
/// which would have no place on the page.
pub fn std_lexicon() -> Result<String, String> {
    render(FUNCTIONS, &PACKAGES)
}

/// The lexicon of `functions`, grouped under the prelude and `packages`.
fn render(functions: &[StdFn], packages: &[StdPackage]) -> Result<String, String> {
    let undescribed: Vec<String> = functions
        .iter()
        .filter(|f| !is_one_line(f.description))
        .map(qualified)
        .collect();
    if !undescribed.is_empty() {
        return Err(format!(
            "std functions without a one-line description: {}",
            undescribed.join(", ")
        ));
    }
    let homeless: Vec<String> = functions
        .iter()
        .filter(|f| {
            f.ns.is_some_and(|ns| !packages.iter().any(|p| p.binds == ns))
        })
        .map(qualified)
        .collect();
    if !homeless.is_empty() {
        return Err(format!(
            "std functions in a namespace no package binds: {}",
            homeless.join(", ")
        ));
    }

    let mut page = INTRO.to_owned();
    section(
        &mut page,
        "The prelude",
        "Built in: every file calls these without an import.",
        functions.iter().filter(|f| f.ns.is_none()),
    );
    for package in packages {
        section(
            &mut page,
            &format!("`{}`", package.path),
            &provides(package),
            functions.iter().filter(|f| f.ns == Some(package.binds)),
        );
    }
    Ok(page)
}

/// Whether `description` fits one table cell: some text, on one line, with no `|`.
fn is_one_line(description: &str) -> bool {
    !description.trim().is_empty() && !description.contains(['\n', '|'])
}

/// A function's name as code writes it: `fs.exists`, or `sh` for the prelude's.
fn qualified(f: &StdFn) -> String {
    match f.ns {
        Some(ns) => format!("{ns}.{}", f.name),
        None => f.name.to_owned(),
    }
}

/// A package's line under its heading: what its import binds, the kind it provides and the
/// types it declares.
fn provides(package: &StdPackage) -> String {
    let mut line = format!("`import \"{}\"` binds `{}`.", package.path, package.binds);
    if let Some(kind) = package.kind {
        let _ = write!(line, " Provides the service kind `{kind}`.");
    }
    if let Some(agent) = package.agent {
        let _ = write!(line, " Provides the agent kind `{agent}`.");
    }
    if !package.types.is_empty() {
        let types: Vec<String> = package
            .types
            .iter()
            .map(|ty| format!("`{}.{ty}`", package.binds))
            .collect();
        let _ = write!(line, " Types: {}.", types.join(", "));
    }
    line
}

/// Writes one package's section: its heading, its line and a table of `functions`, or
/// `No functions.` when it has none.
fn section<'a>(
    page: &mut String,
    heading: &str,
    about: &str,
    functions: impl Iterator<Item = &'a StdFn>,
) {
    let _ = write!(page, "\n## {heading}\n\n{about}\n\n");
    let rows: Vec<String> = functions
        .map(|f| format!("| `{}` | {} |", written(f), f.description))
        .collect();
    if rows.is_empty() {
        page.push_str("No functions.\n");
    } else {
        page.push_str("| Signature | Does |\n| --- | --- |\n");
        for row in rows {
            let _ = writeln!(page, "{row}");
        }
    }
}

/// A function's signature as the reference writes it:
/// `fs.read_file(path: string) -> result[string, fs.Error]`. A function that returns nothing,
/// or never returns, writes no arrow; one whose type is taken from its collection writes
/// `list[T]`, one that returns the number it was given writes `int or float`, one that
/// returns a value of the type it was given writes `T`, and an agent's session, which
/// replies as the agent it was given does, writes `[T]` on both.
fn written(f: &StdFn) -> String {
    let params: Vec<String> = f.params.iter().map(written_param).collect();
    let mut text = format!("{}({})", qualified(f), params.join(", "));
    if matches!(f.ret, Some(StdTy::Same | StdTy::Values)) {
        text.push_str(" -> list[T]");
        return text;
    }
    if let Some(session @ StdTy::Session(_)) = &f.ret {
        let _ = write!(text, " -> {}[T]", session.ty());
        return text;
    }
    match f.signature().rets.as_slice() {
        [] | [Type::Never] => {}
        _ if f.returns_its_number() => text.push_str(" -> int or float"),
        [Type::Result(_, error)] if f.takes_a_type() => {
            let _ = write!(text, " -> result[T, {error}]");
        }
        rets => {
            let _ = write!(text, " -> {}", show_types(rets));
        }
    }
    text
}

/// A parameter as a signature writes it: `~` before a named-only one, no type for one that
/// takes several kinds of value, and a default written `name := value`, as `afkd fmt` prints
/// one whose type is the default's, else `name: T = value`, as for `nil` or `{ }`.
fn written_param(p: &StdParam) -> String {
    let mark = if p.named_only { "~" } else { "" };
    let name = p.name;
    let ty = match p.ty.param() {
        ParamTy::Is(ty) => ty,
        // A daemon call's service or lane, which a call names as a string.
        param @ (ParamTy::ServiceName | ParamTy::LaneName) => param.ty(),
        _ => {
            return match p.default {
                Some(value) => format!("{mark}{name} := {value}"),
                None => format!("{mark}{name}"),
            }
        }
    };
    match p.default {
        None if matches!(p.ty, StdTy::Agent(_)) => format!("{mark}{name}: {ty}[T]"),
        None => format!("{mark}{name}: {ty}"),
        Some(value) if matches!(ty, Type::Optional(_) | Type::Map(_)) => {
            format!("{mark}{name}: {ty} = {value}")
        }
        Some(value) => format!("{mark}{name} := {value}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stdlib::{fun, lookup, SESSION};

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

    /// The `## ` headings of `page`, in order.
    fn headings(page: &str) -> Vec<&str> {
        page.lines().filter_map(|l| l.strip_prefix("## ")).collect()
    }

    #[test]
    fn lists_every_package_and_every_function() {
        let page = std_lexicon().unwrap();
        let mut expected = vec!["The prelude".to_owned()];
        expected.extend(PACKAGES.iter().map(|p| format!("`{}`", p.path)));
        assert_eq!(headings(&page), expected, "{page}");

        // Each function's row sits under its own package's heading.
        let mut rows = 0;
        let mut heading = "";
        for line in page.lines() {
            if let Some(h) = line.strip_prefix("## ") {
                heading = h;
            } else if let Some(row) = line.strip_prefix("| `") {
                rows += 1;
                let name = row.split('(').next().unwrap();
                let f = match name.split_once('.') {
                    Some((ns, name)) => lookup(Some(ns), name),
                    None => lookup(None, name),
                };
                let f = f.unwrap_or_else(|| panic!("a row for no function: {line}"));
                let home = match f.ns {
                    None => "The prelude".to_owned(),
                    Some(ns) => {
                        let package = PACKAGES.iter().find(|p| p.binds == ns).unwrap();
                        format!("`{}`", package.path)
                    }
                };
                assert_eq!(heading, home, "{line}");
                assert!(line.ends_with(&format!(" {} |", f.description)), "{line}");
            }
        }
        assert_eq!(rows, FUNCTIONS.len(), "{page}");

        assert!(
            page.contains(
                "## `afkd`\n\n`import \"afkd\"` binds `afkd`. Types: `afkd.Run`, \
                 `afkd.Outcome`, `afkd.Scope`, `afkd.Service`, `afkd.Sandbox`, `afkd.Queue`, \
                 `afkd.Daemon`, `afkd.Process_Result`, `afkd.Process_Error`, `afkd.Error`, \
                 `afkd.Daemon_Error`.\n\n| Signature | Does |\n"
            ),
            "{page}"
        );
        assert!(
            page.contains(
                "## `service:daily`\n\n`import \"service:daily\"` binds `daily`. Provides the \
                 service kind `daily`.\n\nNo functions.\n"
            ),
            "{page}"
        );
        assert!(
            page.contains(
                "## `agent:claude`\n\n`import \"agent:claude\"` binds `claude`. Provides \
                 the agent kind `claude`. Types: `claude.Agent`, \
                 `claude.Session`, `claude.Error`, `claude.Effort`.\n\n| Signature | Does |\n"
            ),
            "{page}"
        );
        assert!(page.starts_with("# Standard library\n\n"), "{page}");
    }

    #[test]
    fn signatures_write_named_only_marks_and_defaults() {
        let written_as = |ns, name| written(lookup(ns, name).unwrap());
        assert_eq!(
            written_as(None, "sh"),
            "sh(cmd, ~timeout := 10m, ~detached := false, ~capture := true, ~cwd := \".\", \
             ~env: map[string] = { }) -> afkd.Process_Result"
        );
        assert_eq!(
            written_as(Some("afkd"), "start"),
            "afkd.start(s: string, ~wait: bool? = nil, ~timeout := 10m, ~daemon: afkd.Daemon? = \
             nil) -> afkd.Daemon_Error?"
        );
        assert_eq!(
            written_as(Some("afkd"), "connect"),
            "afkd.connect(endpoint: string, ~password: string? = nil) -> afkd.Daemon"
        );
        assert_eq!(
            written_as(Some("afkd"), "set_capacity"),
            "afkd.set_capacity(q: string, capacity: int, ~daemon: afkd.Daemon? = nil) -> \
             afkd.Daemon_Error?"
        );
        assert_eq!(
            written_as(Some("git"), "is_merged"),
            "git.is_merged(commit: string, ~into: string) -> result[bool, git.Error]"
        );
        assert_eq!(
            written_as(Some("git"), "changed_files"),
            "git.changed_files(from: string, ~to := \"HEAD\") -> result[list[string], git.Error]"
        );
        assert_eq!(
            written_as(Some("git"), "current_branch"),
            "git.current_branch() -> result[string?, git.Error]"
        );
        assert_eq!(
            written_as(Some("git"), "push"),
            "git.push(remote: string, ref: string, ~force := false) -> git.Error?"
        );
        assert_eq!(
            written_as(Some("git"), "add"),
            "git.add(paths: list[string]) -> git.Error?"
        );
        assert_eq!(written_as(None, "fail"), "fail(reason := \"failed\")");
        assert_eq!(written_as(None, "delete_key"), "delete_key(m, key)");
        assert_eq!(
            written_as(Some("json"), "strings"),
            "json.strings(text: string, path: string) -> result[list[string], json.Error]"
        );
        assert_eq!(
            written_as(Some("json"), "decode"),
            "json.decode(text: string, T) -> result[T, json.Error]"
        );
        assert_eq!(
            written_as(Some("json"), "encode"),
            "json.encode(value, ~indent := false) -> string"
        );
        assert_eq!(
            written_as(Some("claude"), SESSION),
            "claude.session(agent: claude.Agent[T], ~key: string? = nil) -> claude.Session[T]"
        );
        assert_eq!(
            written_as(Some("io"), "println"),
            "io.println(text := \"\")"
        );
        assert_eq!(written_as(Some("time"), "now"), "time.now() -> time.Time");
        assert_eq!(written_as(None, "sort"), "sort(xs) -> list[T]");
        assert_eq!(written_as(None, "reverse"), "reverse(xs) -> list[T]");
        assert_eq!(
            written_as(None, "slice"),
            "slice(xs, from: int, ~to: int? = nil) -> list[T]"
        );
        assert_eq!(written_as(None, "unique"), "unique(xs) -> list[T]");
        assert_eq!(written_as(None, "keys"), "keys(m) -> list[string]");
        assert_eq!(written_as(None, "values"), "values(m) -> list[T]");
        assert_eq!(
            written_as(Some("math"), "round"),
            "math.round(x: float, ~places := 0) -> float"
        );
        assert_eq!(
            written_as(Some("math"), "abs"),
            "math.abs(x) -> int or float"
        );
        assert_eq!(
            written_as(Some("math"), "sum"),
            "math.sum(xs) -> int or float"
        );
        assert_eq!(
            written_as(Some("csv"), "decode"),
            "csv.decode(text: string, ~sep := \",\") -> result[list[map[string]], csv.Error]"
        );
        assert_eq!(
            written_as(Some("csv"), "decode_rows"),
            "csv.decode_rows(text: string, ~sep := \",\") -> \
             result[list[list[string]], csv.Error]"
        );
        assert_eq!(
            written_as(Some("csv"), "encode"),
            "csv.encode(rows: list[list[string]], ~sep := \",\") -> string"
        );
        assert_eq!(
            written_as(Some("http"), "get"),
            "http.get(url: string, ~headers: map[string] = { }, ~timeout := 30s) -> \
             result[http.Response, http.Error]"
        );
        assert_eq!(
            written_as(Some("http"), "post"),
            "http.post(url: string, body: string, ~headers: map[string] = { }, \
             ~timeout := 30s) -> result[http.Response, http.Error]"
        );
        assert_eq!(
            written_as(Some("http"), "request"),
            "http.request(method: string, url: string, ~body := \"\", \
             ~headers: map[string] = { }, ~timeout := 30s) \
             -> result[http.Response, http.Error]"
        );
        assert_eq!(
            written_as(Some("path"), "join"),
            "path.join(parts: list[string]) -> string"
        );
        assert_eq!(written_as(Some("path"), "home"), "path.home() -> string?");
        assert_eq!(
            written_as(Some("fs"), "stat"),
            "fs.stat(path: string) -> result[fs.Stat, fs.Error]"
        );
        assert_eq!(
            written_as(Some("fs"), "glob"),
            "fs.glob(pattern: string) -> result[list[string], fs.Error]"
        );
        assert_eq!(
            written_as(Some("fs"), "temp_dir"),
            "fs.temp_dir() -> afkd.Scope"
        );
        assert_eq!(
            written_as(Some("fs"), "lock"),
            "fs.lock(path: string) -> afkd.Scope"
        );
        assert_eq!(
            written_as(Some("str"), "split"),
            "str.split(s: string, sep: string) -> list[string]"
        );
        assert_eq!(
            written_as(Some("str"), "join"),
            "str.join(xs: list[string], sep: string) -> string"
        );
        assert_eq!(
            written_as(Some("str"), "contains"),
            "str.contains(s: string, sub: string) -> bool"
        );
    }

    /// The page and the hand-written reference write every signature alike, so neither can
    /// drift from the other.
    #[test]
    fn every_signature_is_reference_14s() {
        let reference = reference_14();
        let missing: Vec<String> = FUNCTIONS
            .iter()
            .map(written)
            .filter(|sig| !reference.contains(&format!("`{sig}`")))
            .collect();
        assert_eq!(
            missing,
            Vec::<String>::new(),
            "signatures §14 does not write"
        );
    }

    #[test]
    fn every_std_function_has_a_one_line_description() {
        let undescribed: Vec<String> = FUNCTIONS
            .iter()
            .filter(|f| !is_one_line(f.description))
            .map(qualified)
            .collect();
        assert_eq!(undescribed, Vec::<String>::new());
    }

    #[test]
    fn refuses_a_function_without_a_description() {
        let functions = [
            fun(Some("fs"), "exists", &[], None, ""),
            fun(None, "len", &[], None, "whether it is there"),
            fun(Some("io"), "print", &[], None, "writes `text`\nto stdout"),
            fun(None, "sh", &[], None, "runs `a | b`"),
        ];
        assert_eq!(
            render(&functions, &PACKAGES),
            Err("std functions without a one-line description: fs.exists, io.print, sh".to_owned())
        );
    }

    #[test]
    fn refuses_a_function_no_package_holds() {
        let functions = [
            fun(None, "len", &[], None, "counts"),
            fun(Some("net"), "get", &[], None, "fetches a page"),
        ];
        assert_eq!(
            render(&functions, &PACKAGES),
            Err("std functions in a namespace no package binds: net.get".to_owned())
        );
    }
}
