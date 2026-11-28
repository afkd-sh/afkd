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

Each package's table is followed by one entry per function, with its signature, what it does, \
each parameter, what it Returns, its Errors when it can fail, and the Faults that fail the run \
instead of giving an error.

Each function takes the value it works on as its first argument, so `x |> f(a)` is the call \
`f(x, a)` and a chain of calls reads in the order it runs: \
`lines[1] |> str.trim |> int.from_str` trims the line, then parses it \
([§3.8](reference.md#38-pipes)).
";

/// The lexicon of the standard library as one markdown page, for a load that knows the agent
/// kinds `agents`: the prelude, then every std package in the collections' order, each with a
/// table of its functions' signatures and descriptions, and after it an entry for each
/// function with its parameters, what it returns, its errors and its faults.
///
/// # Errors
///
/// A one-line message naming every function whose description is empty, spans lines or holds
/// a `|`, which would break its table row; or every function whose namespace no package binds,
/// which would have no place on the page; or every function, parameter, return or errors text
/// that is not described in full: a parameter without a description, or a defaulted one
/// whose description does not name its default in backticks, a function without a returns
/// text, a fallible function without an errors text, or an infallible one with one.
pub fn std_lexicon(agents: &'static [AgentDecl]) -> Result<String, String> {
    let packages: Vec<PackageRef> = collection::all(agents).collect();
    render(FUNCTIONS, agent_fns, &packages)
}

/// The lexicon of `functions`, grouped under the prelude and `packages`; an agent package's
/// functions are those `own` gives for its kind, and the page shows them beside `functions`.
fn render(
    functions: &[StdFn],
    own: fn(&'static AgentDecl) -> Vec<StdFn>,
    packages: &[PackageRef],
) -> Result<String, String> {
    let agent_owned: Vec<Vec<StdFn>> = packages
        .iter()
        .map(|package| package.agent().map_or_default(own))
        .collect();
    let shown: Vec<StdFn> = functions
        .iter()
        .copied()
        .chain(agent_owned.iter().flatten().copied())
        .collect();

    let undescribed: Vec<String> = shown
        .iter()
        .filter(|f| !is_one_line(f.description))
        .map(StdFn::qualified)
        .collect();
    if !undescribed.is_empty() {
        return Err(format!(
            "std functions without a one-line description: {}",
            undescribed.join(", ")
        ));
    }
    let homeless: Vec<String> = shown
        .iter()
        .filter(|f| {
            f.ns.is_some_and(|ns| !packages.iter().any(|p| p.binds() == ns))
        })
        .map(StdFn::qualified)
        .collect();
    if !homeless.is_empty() {
        return Err(format!(
            "std functions in a namespace no package binds: {}",
            homeless.join(", ")
        ));
    }
    let gapped: Vec<String> = shown.iter().flat_map(gaps).collect();
    if !gapped.is_empty() {
        return Err(format!(
            "std functions without a full description: {}",
            gapped.join(", ")
        ));
    }

    let mut page = INTRO.to_owned();
    let prelude: Vec<StdFn> = (functions.iter())
        .filter(|f| f.ns.is_none())
        .copied()
        .collect();
    section(
        &mut page,
        "The prelude",
        "Built in: every file calls these without an import.",
        &prelude,
    );
    for (&package, agent_own) in packages.iter().zip(&agent_owned) {
        let own: Vec<StdFn> = match package.agent() {
            Some(_) => agent_own.clone(),
            None => (functions.iter())
                .filter(|f| f.ns == Some(package.binds()))
                .copied()
                .collect(),
        };
        section(
            &mut page,
            &format!("`{}`", package.path()),
            &provides(package),
            &own,
        );
    }
    Ok(page)
}

/// Whether `description` fits one table cell: some text, on one line, with no `|`.
fn is_one_line(description: &str) -> bool {
    !description.trim().is_empty() && !description.contains(['\n', '|'])
}

/// Whether `text` is some text on one line, as a parameter's, returns' or errors' is.
fn is_text(text: &str) -> bool {
    !text.trim().is_empty() && !text.contains('\n')
}

/// What `f` lacks of a full description, each as the refusal names it: `sh(timeout)` for a
/// parameter without a description, or a defaulted one whose description does not hold its
/// default in backticks; `len returns` for a function that says nothing of what it returns;
/// `fs.read_file errors` for a fallible function with no errors text, or an infallible one
/// with some.
fn gaps(f: &StdFn) -> Vec<String> {
    let name = f.qualified();
    let mut gaps: Vec<String> = f
        .params
        .iter()
        .filter(|p| {
            !is_text(p.description)
                || p.default
                    .is_some_and(|value| !p.description.contains(&format!("`{value}`")))
        })
        .map(|p| format!("{name}({})", p.name))
        .collect();
    if !is_text(f.returns) {
        gaps.push(format!("{name} returns"));
    }
    let errors_wrong = match f.error {
        Some(_) => !is_text(f.error_messages),
        None => !f.error_messages.is_empty(),
    };
    if errors_wrong {
        gaps.push(format!("{name} errors"));
    }
    gaps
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
/// saying whether the function runs at load, then an entry for each function, or
/// `No functions.` when it has none.
fn section(page: &mut String, heading: &str, about: &str, functions: &[StdFn]) {
    let _ = write!(page, "\n## {heading}\n\n{about}\n\n");
    if functions.is_empty() {
        page.push_str("No functions.\n");
        return;
    }
    page.push_str("| Signature | Does | At load |\n| --- | --- | --- |\n");
    for f in functions {
        let at_load = if f.at_load { "yes" } else { "no" };
        let _ = writeln!(page, "| `{}` | {} | {at_load} |", written(f), f.description);
    }
    for f in functions {
        entry(page, f);
    }
}

/// Writes one function's entry: its heading, its signature, its summary, a list of its
/// parameters, what it returns, the type of its error and what that reports when it can
/// fail, and the faults that fail the run, each of which is a code span.
fn entry(page: &mut String, f: &StdFn) {
    let _ = write!(
        page,
        "\n### `{}`\n\n`{}`\n\n{}\n\n",
        f.qualified(),
        written(f),
        f.description
    );
    for p in f.params {
        let _ = writeln!(page, "- `{}`: {}", p.name, p.description);
    }
    if !f.params.is_empty() {
        page.push('\n');
    }
    let _ = writeln!(page, "**Returns:** {}", f.returns);
    if let Some(error) = f.error {
        let _ = write!(
            page,
            "\n**Errors:** `{}`: {}\n",
            error.ty(),
            f.error_messages
        );
    }
    let faults = f.fault_messages();
    if !faults.is_empty() {
        page.push_str("\n**Faults:**\n\n");
        for fault in faults {
            let _ = writeln!(page, "- `{fault}`");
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
        return format!("{}(p, param=value, …) -> proc(…)", f.qualified());
    }
    let params: Vec<String> = f.params.iter().map(|p| written_param(f, p)).collect();
    let brackets = if f.takes_a_type() { "[T]" } else { "" };
    let mut text = format!("{}{brackets}({})", f.qualified(), params.join(", "));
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
    use crate::stdlib::{effect, find, fun, named_default, pos, StdError, SESSION};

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
            .map(StdFn::qualified)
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
            .map(StdFn::qualified)
            .collect();
        assert_eq!(undescribed, Vec::<String>::new());
    }

    #[test]
    fn every_std_function_is_described_in_full() {
        let gapped: Vec<String> = every_function().iter().flat_map(gaps).collect();
        assert_eq!(
            gapped,
            Vec::<String>::new(),
            "std functions without a full description"
        );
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
            render(&functions, agent_fns, &packages()),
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
            render(&functions, agent_fns, &packages()),
            Err("std functions in a namespace no package binds: web.get".to_owned())
        );
    }

    const NAMED: &[StdParam] = &[pos("path", StdTy::Str).described("The file.")];
    const BARE: &[StdParam] = &[pos("path", StdTy::Str)];
    const NO_DEFAULT: &[StdParam] =
        &[named_default("timeout", StdTy::Duration, "10m").described("How long it may take.")];
    const COMPLETE: &[StdParam] = &[
        named_default("timeout", StdTy::Duration, "10m").described("It takes `10m` by default.")
    ];
    const UNDESCRIBED: &[StdParam] = &[pos("agent", StdTy::Agent)];

    #[test]
    fn refuses_a_function_described_only_in_part() {
        let functions = [
            fun(
                Some("fs"),
                "exists",
                BARE,
                Some(StdTy::Bool),
                "whether it is there",
            )
            .giving("`true` when it is."),
            fun(None, "sh", NO_DEFAULT, Some(StdTy::Int), "runs a command").giving("The result."),
            fun(None, "len", NAMED, Some(StdTy::Int), "counts"),
            effect(
                Some("fs"),
                "read_file",
                NAMED,
                StdError::Of("fs"),
                "reads a file",
            ),
            fun(Some("io"), "print", NAMED, None, "writes `text`")
                .giving("Nothing.")
                .failing_with("Never."),
            fun(Some("io"), "println", COMPLETE, None, "writes a line").giving("Nothing."),
        ];
        assert_eq!(
            render(&functions, agent_fns, &packages()),
            Err(
                "std functions without a full description: fs.exists(path), sh(timeout), \
                 len returns, fs.read_file errors, io.print errors"
                    .to_owned()
            )
        );
    }

    #[test]
    fn refuses_an_undescribed_agent_function() {
        let page = render(
            &[],
            |decl| {
                agent_fns(decl)
                    .into_iter()
                    .map(|f| StdFn {
                        params: UNDESCRIBED,
                        ..f
                    })
                    .collect()
            },
            &packages(),
        );
        assert_eq!(
            page,
            Err(
                "std functions without a full description: claude.session(agent), \
                 codex.session(agent)"
                    .to_owned()
            )
        );
    }

    #[test]
    fn sh_s_entry_shows_its_parameters_returns_errors_and_faults() {
        let page = std_lexicon(crate::agent::fixture()).unwrap();
        let sh = find(None, "sh", crate::agent::fixture()).unwrap();
        let mut params = String::new();
        for p in sh.params {
            let _ = writeln!(params, "- `{}`: {}", p.name, p.description);
        }
        let entry = format!(
            "\n### `sh`\n\n`{}`\n\n{}\n\n{params}\n**Returns:** {}\n\n**Errors:** \
             `afkd.Process_Error`: {}\n\n**Faults:**\n\n- `sh's timeout cannot be negative`\n",
            written(&sh),
            sh.description,
            sh.returns,
            sh.error_messages
        );
        assert!(page.contains(&entry), "{entry}\nis not in\n{page}");
        assert!(!page.contains("<fn>"), "{page}");
        assert!(entry.contains("- `timeout`: How long the command may run, `10m` by default."));
    }

    #[test]
    fn every_function_has_an_entry_under_its_package() {
        let page = std_lexicon(crate::agent::fixture()).unwrap();
        // The page's sections, each as its heading and its text.
        let sections: Vec<(&str, &str)> = page
            .split("\n## ")
            .skip(1)
            .map(|section| section.split_once('\n').unwrap())
            .collect();
        for f in every_function() {
            let home = match f.ns {
                None => "The prelude".to_owned(),
                Some(ns) => {
                    let package = packages().into_iter().find(|p| p.binds() == ns).unwrap();
                    format!("`{}`", package.path())
                }
            };
            let (_, text) = sections
                .iter()
                .find(|(heading, _)| *heading == home)
                .unwrap_or_else(|| panic!("no section {home}"));
            let heading = format!("\n### `{}`\n", f.qualified());
            assert_eq!(text.matches(&heading).count(), 1, "{}", f.qualified());
            // The entry's lines: the heading, the signature and the summary.
            let at = text.find(&heading).unwrap() + heading.len();
            let mut lines = text[at..].lines().filter(|line| !line.is_empty());
            assert_eq!(lines.next(), Some(format!("`{}`", written(&f)).as_str()));
            let summary = lines.next().unwrap();
            let row = format!("| `{}` | ", written(&f));
            let does = text
                .lines()
                .find_map(|line| line.strip_prefix(&row))
                .unwrap_or_else(|| panic!("no row for {}", f.qualified()));
            assert!(
                does.starts_with(&format!("{summary} | ")),
                "{}: {summary:?} is not its row's Does cell in {does:?}",
                f.qualified()
            );
        }
        let entries = page.lines().filter(|l| l.starts_with("### `")).count();
        assert_eq!(entries, every_function().len());
    }
}
