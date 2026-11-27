//! A signature is written as the reference's §14 writes it, so the page and the reference
//! read the same; a test holds them to it.

use std::fmt::Write as _;

use super::{agent_fns, StdFn, StdParam, StdTy, FUNCTIONS};
use crate::agent::AgentDecl;
use crate::collection::{self, PackageRef};
use crate::types::{show_types, ParamTy, Type};

/// The page's title and its opening prose, which the site lifts into the page's frontmatter.
const INTRO: &str = "# Standard library

Every function of afkd's standard library, package by package, with the signature the checker \
binds a call against and what it does. This page is generated from the checker's own table when \
the site is built.

In a signature, `~` marks a named-only parameter and a default is written as a parameter's is. \
A § number is a section of the [language reference](reference.md#14-standard-library), which says \
how each function behaves in full.

A function whose row says `yes` under At load also runs at load: in a constant, a setting or a \
parameter's default, and in a proc one of them calls ([§5.2](reference.md#52-constants)), \
computing what it computes in a run.

Each function takes the value it works on as its first argument, so `x |> f(a)` is the call \
`f(x, a)` and a chain of calls reads in the order it runs: \
`lines[1] |> str.trim |> int.from_str` trims the line, then parses it \
([§3.8](reference.md#38-pipes)).
";

/// The lexicon of the standard library as one markdown page, for a load that knows the agent
/// kinds `agents`: the prelude, then every std package in the collections' order, each with a
/// table of its functions' signatures and descriptions.
///
/// # Errors
///
/// A one-line message naming every function whose description is empty, spans lines or holds
/// a `|`, which would break its table row; or every function whose namespace no package binds,
/// which would have no place on the page.
pub fn std_lexicon(agents: &'static [AgentDecl]) -> Result<String, String> {
    let packages: Vec<PackageRef> = collection::all(agents).collect();
    render(FUNCTIONS, &packages)
}

/// The lexicon of `functions`, grouped under the prelude and `packages`; an agent package's
/// functions are its kind's own.
fn render(functions: &[StdFn], packages: &[PackageRef]) -> Result<String, String> {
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
            f.ns.is_some_and(|ns| !packages.iter().any(|p| p.binds() == ns))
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
    for &package in packages {
        let own = match package.agent() {
            Some(decl) => agent_fns(decl),
            None => (functions.iter())
                .filter(|f| f.ns == Some(package.binds()))
                .copied()
                .collect(),
        };
        section(
            &mut page,
            &format!("`{}`", package.path()),
            &provides(package),
            own.iter(),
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
fn provides(package: PackageRef) -> String {
    let mut line = format!(
        "`import \"{}\"` binds `{}`.",
        package.path(),
        package.binds()
    );
    if let Some(kind) = package.kind() {
        let _ = write!(line, " Provides the service kind `{kind}`.");
    }
    if let Some(decl) = package.agent() {
        let _ = write!(line, " Provides the agent kind `{}`.", decl.kind);
    }
    if !package.types().is_empty() {
        let types: Vec<String> = package
            .types()
            .iter()
            .map(|ty| format!("`{}.{ty}`", package.binds()))
            .collect();
        let _ = write!(line, " Types: {}.", types.join(", "));
    }
    line
}

/// Writes one package's section: its heading, its line and a table of `functions`, each row
/// saying whether the function runs at load, or `No functions.` when it has none.
fn section<'a>(
    page: &mut String,
    heading: &str,
    about: &str,
    functions: impl Iterator<Item = &'a StdFn>,
) {
    let _ = write!(page, "\n## {heading}\n\n{about}\n\n");
    let rows: Vec<String> = functions
        .map(|f| {
            let at_load = if f.at_load { "yes" } else { "no" };
            format!("| `{}` | {} | {at_load} |", written(f), f.description)
        })
        .collect();
    if rows.is_empty() {
        page.push_str("No functions.\n");
    } else {
        page.push_str("| Signature | Does | At load |\n| --- | --- | --- |\n");
        for row in rows {
            let _ = writeln!(page, "{row}");
        }
    }
}

/// A function's signature as the reference writes it:
/// `fs.read_file(path: str) -> result[str, fs.Error]`. A function that returns nothing
/// writes no arrow, and one that never returns `-> !`; one whose type is taken from its
/// collection writes `list[T]`, `keys` and `values` the letters of a map's key and value,
/// `list[K]` and `list[V]`, one that returns the number it was given writes `int or
/// float`, one that takes a type in brackets writes `[T]` after its name and returns `T`, an
/// agent's session, which replies as the agent it was given does, writes `[T]` on both,
/// `fn.partial`, which sets parameters of its proc by name, writes `param=value, …` and a
/// `proc(…)`, an `fn` function writes its list, procs and return in their letters,
/// `list[T]`, `proc(x: T) -> U`, `T?`, and a parameter the caller passes `mut` writes `mut `
/// before its name: `list.push(mut xs: list[T], x: T)`.
fn written(f: &StdFn) -> String {
    // `fn.partial` sets any of its proc's parameters by name.
    if f.binds_a_proc() {
        return format!("{}(p, param=value, …) -> proc(…)", qualified(f));
    }
    let params: Vec<String> = f.params.iter().map(|p| written_param(f, p)).collect();
    let brackets = if f.takes_a_type() { "[T]" } else { "" };
    let mut text = format!("{}{brackets}({})", qualified(f), params.join(", "));
    if let Some(ret) = f.ret.and_then(StdTy::higher_written) {
        let _ = write!(text, " -> {ret}");
        return text;
    }
    let collected = match f.ret {
        Some(StdTy::Same) => Some('T'),
        Some(StdTy::Keys) => Some('K'),
        Some(StdTy::Values) => Some('V'),
        _ => None,
    };
    if let Some(letter) = collected {
        let _ = write!(text, " -> list[{letter}]");
        return text;
    }
    if let Some(session @ StdTy::Session) = f.ret {
        let _ = write!(text, " -> {}[T]", session.ty(f.agent));
        return text;
    }
    match f.signature().rets.as_slice() {
        [] => {}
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

/// A parameter as a signature writes it: `~` before a named-only one, `mut ` before one the
/// caller passes its variable to, no type for one that takes several kinds of value but a
/// `list` or `fn` function's list, item and procs, written in their letters, and a default
/// written `name := value`, as `afkd fmt` prints one whose type is the default's, else
/// `name: T = value`, as for `nil`, `{ }` or `Normal`.
fn written_param(f: &StdFn, p: &StdParam) -> String {
    let mark = match (p.named_only, p.mutable) {
        (true, _) => "~",
        (false, true) => "mut ",
        (false, false) => "",
    };
    let name = p.name;
    if let Some(ty) = p.ty.higher_written() {
        return format!("{mark}{name}: {ty}");
    }
    let ty = match p.ty.param(f.agent) {
        ParamTy::Is(ty) => ty,
        // A daemon call's service or lane, which a call names as a string, `sh`'s `str` and
        // `exec`'s `list[str]`.
        param @ (ParamTy::ServiceName | ParamTy::LaneName | ParamTy::Command | ParamTy::Argv) => {
            param.ty()
        }
        _ => {
            return match p.default {
                Some(value) => format!("{mark}{name} := {value}"),
                None => format!("{mark}{name}"),
            }
        }
    };
    match p.default {
        None if matches!(p.ty, StdTy::Agent) => format!("{mark}{name}: {ty}[T]"),
        None => format!("{mark}{name}: {ty}"),
        // An enum member's default cannot tell its own enum, so its type is written.
        Some(value) if matches!(ty, Type::Optional(_) | Type::Map(..) | Type::Enum(_)) => {
            format!("{mark}{name}: {ty} = {value}")
        }
        Some(value) => format!("{mark}{name} := {value}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stdlib::{find, fun, SESSION};

    /// Every function the page lists: the table's, then each fixture agent package's.
    fn every_function() -> Vec<StdFn> {
        let own = crate::agent::fixture().iter().flat_map(agent_fns);
        FUNCTIONS.iter().copied().chain(own).collect()
    }

    /// The packages of the page, the fixture agent kinds' among them.
    fn packages() -> Vec<PackageRef> {
        collection::all(crate::agent::fixture()).collect()
    }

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
        let page = std_lexicon(crate::agent::fixture()).unwrap();
        let mut expected = vec!["The prelude".to_owned()];
        expected.extend(packages().iter().map(|p| format!("`{}`", p.path())));
        assert_eq!(headings(&page), expected, "{page}");

        // Each function's row sits under its own package's heading.
        let mut rows = 0;
        let mut heading = "";
        for line in page.lines() {
            if let Some(h) = line.strip_prefix("## ") {
                heading = h;
            } else if let Some(row) = line.strip_prefix("| `") {
                rows += 1;
                // A name ends at its call's `(`, or at the `[T]` of one that takes a type.
                let name = row.split(['(', '[']).next().unwrap();
                let f = match name.split_once('.') {
                    Some((ns, name)) => find(Some(ns), name, crate::agent::fixture()),
                    None => find(None, name, crate::agent::fixture()),
                };
                let f = f.unwrap_or_else(|| panic!("a row for no function: {line}"));
                let home = match f.ns {
                    None => "The prelude".to_owned(),
                    Some(ns) => {
                        let package = packages().into_iter().find(|p| p.binds() == ns).unwrap();
                        format!("`{}`", package.path())
                    }
                };
                assert_eq!(heading, home, "{line}");
                let at_load = if f.at_load { "yes" } else { "no" };
                assert!(
                    line.ends_with(&format!(" {} | {at_load} |", f.description)),
                    "{line}"
                );
            }
        }
        assert_eq!(rows, every_function().len(), "{page}");

        assert!(
            page.contains(
                "## `afkd`\n\n`import \"afkd\"` binds `afkd`. Types: `afkd.Run`, \
                 `afkd.Outcome`, `afkd.Scope`, `afkd.Service`, `afkd.Jail`, `afkd.Queue`, \
                 `afkd.Priority`, `afkd.Daemon`, `afkd.Process_Result`, `afkd.Process_Error`, \
                 `afkd.Error`, `afkd.Daemon_Error`.\n\n| Signature | Does | At load |\n"
            ),
            "{page}"
        );
        assert!(
            page.contains(
                "## `svc:daily`\n\n`import \"svc:daily\"` binds `daily`. Provides the \
                 service kind `daily`.\n\nNo functions.\n"
            ),
            "{page}"
        );
        assert!(
            page.contains(
                "## `ai:claude`\n\n`import \"ai:claude\"` binds `claude`. Provides \
                 the agent kind `claude`. Types: `claude.Agent`, \
                 `claude.Session`, `claude.Error`, `claude.Effort`.\n\n| Signature | Does | At load |\n"
            ),
            "{page}"
        );
        assert!(page.starts_with("# Standard library\n\n"), "{page}");
    }

    #[test]
    fn the_intro_shows_a_chain_of_calls_piped() {
        let page = std_lexicon(crate::agent::fixture()).unwrap();
        let intro = &page[..page.find("\n## ").expect("a first section")];
        assert!(
            intro.contains(
                "so `x |> f(a)` is the call `f(x, a)` and a chain of calls reads in the order it \
                 runs: `lines[1] |> str.trim |> int.from_str` trims the line, then parses it \
                 ([§3.8](reference.md#38-pipes))."
            ),
            "{intro}"
        );
    }

    #[test]
    fn signatures_write_named_only_marks_and_defaults() {
        let written_as = |ns, name| written(&find(ns, name, crate::agent::fixture()).unwrap());
        assert_eq!(
            written_as(None, "sh"),
            "sh(cmd: str, ~timeout := 10m, ~detached := false, ~capture := true, ~cwd := \".\", \
             ~env: map[str, str] = { }) -> result[afkd.Process_Result, afkd.Process_Error]"
        );
        assert_eq!(
            written_as(None, "exec"),
            "exec(argv: list[str], ~timeout := 10m, ~detached := false, ~capture := true, \
             ~cwd := \".\", ~env: map[str, str] = { }) -> \
             result[afkd.Process_Result, afkd.Process_Error]"
        );
        assert_eq!(
            written_as(Some("afkd"), "start"),
            "afkd.start(s: str, ~wait := false, ~timeout := 10m, ~daemon: afkd.Daemon? = nil) \
             -> result[nil, afkd.Daemon_Error]"
        );
        assert_eq!(
            written_as(Some("afkd"), "connect"),
            "afkd.connect(endpoint: str, ~password: str? = nil) -> afkd.Daemon"
        );
        assert_eq!(
            written_as(Some("afkd"), "set_capacity"),
            "afkd.set_capacity(q: str, capacity: int, ~daemon: afkd.Daemon? = nil) -> \
             result[nil, afkd.Daemon_Error]"
        );
        assert_eq!(
            written_as(Some("git"), "is_merged"),
            "git.is_merged(commit: str, ~into: str, ~repo: str? = nil) -> result[bool, git.Error]"
        );
        assert_eq!(
            written_as(Some("git"), "changed_files"),
            "git.changed_files(from: str, ~to := \"HEAD\", ~repo: str? = nil) -> \
             result[list[str], git.Error]"
        );
        assert_eq!(
            written_as(Some("git"), "current_branch"),
            "git.current_branch(~repo: str? = nil) -> result[str?, git.Error]"
        );
        assert_eq!(
            written_as(Some("git"), "push"),
            "git.push(remote: str, ref: str, ~force := false, ~repo: str? = nil) -> \
             result[nil, git.Error]"
        );
        assert_eq!(
            written_as(Some("git"), "add"),
            "git.add(paths: list[str], ~repo: str? = nil) -> result[nil, git.Error]"
        );
        assert_eq!(
            written_as(Some("git"), "worktree"),
            "git.worktree(rev: str, ~repo: str? = nil) -> afkd.Scope"
        );
        assert_eq!(
            written_as(Some("git"), "clone"),
            "git.clone(url: str, dir: str) -> result[nil, git.Error]"
        );
        assert_eq!(written_as(None, "ok"), "ok(r: result[T, E]) -> T?");
        assert_eq!(
            written_as(Some("list"), "push"),
            "list.push(mut xs: list[T], x: T)"
        );
        assert_eq!(
            written_as(Some("list"), "concat"),
            "list.concat(a: list[T], b: list[T]) -> list[T]"
        );
        assert_eq!(
            written_as(Some("result"), "is_ok"),
            "result.is_ok(r: result[T, E]) -> bool"
        );
        assert_eq!(
            written_as(Some("result"), "is_err"),
            "result.is_err(r: result[T, E]) -> bool"
        );
        assert_eq!(written_as(None, "fail"), "fail(reason := \"failed\") -> !");
        assert_eq!(
            written_as(None, "inspect"),
            "inspect(x: T, ~want: str? = nil)"
        );
        assert_eq!(
            written_as(None, "queue"),
            "queue(q: afkd.Queue, ~priority: afkd.Priority = Normal, ~weight := 1) -> afkd.Scope"
        );
        assert_eq!(
            written_as(None, "unqueue"),
            "unqueue(q: afkd.Queue) -> afkd.Scope"
        );
        assert_eq!(
            written_as(Some("map"), "delete"),
            "map.delete(mut m: map[K, V], key: K)"
        );
        assert_eq!(
            written_as(Some("json"), "decode"),
            "json.decode[T](text: str) -> result[T, json.Error]"
        );
        assert_eq!(
            written_as(Some("json"), "encode"),
            "json.encode(value, ~indent := false) -> str"
        );
        assert_eq!(
            written_as(Some("claude"), SESSION),
            "claude.session(agent: claude.Agent[T], ~key: str? = nil) -> claude.Session[T]"
        );
        assert_eq!(
            written_as(Some("io"), "println"),
            "io.println(text := \"\")"
        );
        assert_eq!(written_as(Some("time"), "now"), "time.now() -> time.Time");
        assert_eq!(
            written_as(Some("rnd"), "int"),
            "rnd.int(from: int, to: int) -> int"
        );
        assert_eq!(written_as(Some("rnd"), "uuid_v4"), "rnd.uuid_v4() -> str");
        assert_eq!(
            written_as(Some("fn"), "map"),
            "fn.map(xs: list[T], f: proc(x: T) -> U) -> list[U]"
        );
        assert_eq!(
            written_as(Some("fn"), "filter"),
            "fn.filter(xs: list[T], keep: proc(x: T) -> bool) -> list[T]"
        );
        assert_eq!(
            written_as(Some("fn"), "any"),
            "fn.any(xs: list[T], test: proc(x: T) -> bool) -> bool"
        );
        assert_eq!(
            written_as(Some("fn"), "find"),
            "fn.find(xs: list[T], test: proc(x: T) -> bool) -> T?"
        );
        assert_eq!(
            written_as(Some("fn"), "sort_by"),
            "fn.sort_by(xs: list[T], key: proc(x: T) -> K) -> list[T]"
        );
        assert_eq!(
            written_as(Some("fn"), "compose"),
            "fn.compose(f: proc(x: A) -> B, g: proc(y: B) -> C) -> proc(x: A) -> C"
        );
        assert_eq!(
            written_as(Some("fn"), "partial"),
            "fn.partial(p, param=value, …) -> proc(…)"
        );
        assert_eq!(
            written_as(Some("list"), "contains"),
            "list.contains(xs, x) -> bool"
        );
        assert_eq!(written_as(Some("list"), "sort"), "list.sort(xs) -> list[T]");
        assert_eq!(
            written_as(Some("list"), "reverse"),
            "list.reverse(xs) -> list[T]"
        );
        assert_eq!(
            written_as(Some("list"), "slice"),
            "list.slice(xs, from: int, ~to: int? = nil) -> list[T]"
        );
        assert_eq!(
            written_as(Some("list"), "unique"),
            "list.unique(xs) -> list[T]"
        );
        assert_eq!(written_as(Some("map"), "keys"), "map.keys(m) -> list[K]");
        assert_eq!(
            written_as(Some("map"), "values"),
            "map.values(m) -> list[V]"
        );
        assert_eq!(
            written_as(Some("map"), "has_key"),
            "map.has_key(m, key) -> bool"
        );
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
            "csv.decode(text: str, ~sep := \",\") -> result[list[map[str, str]], csv.Error]"
        );
        assert_eq!(
            written_as(Some("csv"), "decode_rows"),
            "csv.decode_rows(text: str, ~sep := \",\") -> \
             result[list[list[str]], csv.Error]"
        );
        assert_eq!(
            written_as(Some("csv"), "encode"),
            "csv.encode(rows: list[list[str]], ~sep := \",\") -> str"
        );
        assert_eq!(
            written_as(Some("net"), "http_get"),
            "net.http_get(url: str, ~headers: map[str, str] = { }, ~timeout := 30s) -> \
             result[net.Http_Response, net.Http_Error]"
        );
        assert_eq!(
            written_as(Some("net"), "http_post"),
            "net.http_post(url: str, body: str, ~headers: map[str, str] = { }, \
             ~timeout := 30s) -> result[net.Http_Response, net.Http_Error]"
        );
        assert_eq!(
            written_as(Some("net"), "http_request"),
            "net.http_request(method: str, url: str, ~body := \"\", \
             ~headers: map[str, str] = { }, ~timeout := 30s) \
             -> result[net.Http_Response, net.Http_Error]"
        );
        assert_eq!(
            written_as(Some("path"), "join"),
            "path.join(parts: list[str]) -> str"
        );
        assert_eq!(written_as(Some("path"), "home"), "path.home() -> str?");
        assert_eq!(
            written_as(Some("fs"), "stat"),
            "fs.stat(path: str) -> result[fs.Stat, fs.Error]"
        );
        assert_eq!(
            written_as(Some("fs"), "glob"),
            "fs.glob(pattern: str) -> result[list[str], fs.Error]"
        );
        assert_eq!(
            written_as(Some("fs"), "temp_dir"),
            "fs.temp_dir() -> afkd.Scope"
        );
        assert_eq!(
            written_as(Some("fs"), "lock"),
            "fs.lock(path: str) -> afkd.Scope"
        );
        assert_eq!(
            written_as(Some("str"), "split"),
            "str.split(s: str, sep: str) -> list[str]"
        );
        assert_eq!(
            written_as(Some("str"), "join"),
            "str.join(xs: list[str], sep: str) -> str"
        );
        assert_eq!(
            written_as(Some("str"), "contains"),
            "str.contains(s: str, sub: str) -> bool"
        );
        assert_eq!(
            written_as(Some("str"), "slice"),
            "str.slice(s: str, from: int, ~to: int? = nil) -> str"
        );
    }

    /// The page and the hand-written reference write every signature alike, so neither can
    /// drift from the other.
    #[test]
    fn every_signature_is_reference_14s() {
        let reference = reference_14();
        let missing: Vec<String> = every_function()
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

    /// Each function's row in the reference's §14 says whether it runs at load, as its
    /// signature's mark does: a signature table's row, or an agent package's, whose
    /// signature is its last cell but one.
    #[test]
    fn every_reference_row_says_whether_it_runs_at_load() {
        let reference = reference_14();
        let wrong: Vec<String> = every_function()
            .iter()
            .filter(|f| {
                let cell = format!("| `{}` |", written(f));
                let at_load = if f.at_load { "| yes |" } else { "| no |" };
                !reference.lines().any(|line| {
                    line.ends_with(at_load)
                        && (line.starts_with(&cell)
                            || line.ends_with(&format!("{cell} {}", &at_load[2..])))
                })
            })
            .map(qualified)
            .collect();
        assert_eq!(
            wrong,
            Vec::<String>::new(),
            "functions whose §14 row does not say whether they run at load"
        );
    }

    #[test]
    fn every_std_function_has_a_one_line_description() {
        let undescribed: Vec<String> = every_function()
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
            render(&functions, &packages()),
            Err("std functions without a one-line description: fs.exists, io.print, sh".to_owned())
        );
    }

    #[test]
    fn refuses_a_function_no_package_holds() {
        let functions = [
            fun(None, "len", &[], None, "counts"),
            fun(Some("web"), "get", &[], None, "fetches a page"),
        ];
        assert_eq!(
            render(&functions, &packages()),
            Err("std functions in a namespace no package binds: web.get".to_owned())
        );
    }
}
