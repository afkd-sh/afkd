//! The Rust conventions a line scan can hold, over every file under `crates/` that git
//! tracks or would track (`git ls-files --cached --others --exclude-standard`), so a new
//! file is read before it is added. Clippy and rustdoc gate the rest;
//! `docs/agents/10-code.md`, the code-quality bar, names each source and what it leaves
//! to afkd. The checks, each with the source it holds:
//!
//! - a full-line comment fits the code's margin, `rustfmt.toml`'s `max_width` (the style
//!   guide's comment width, at afkd's 100 columns);
//! - a `//!` line belongs to a file's opening block, never to an inline `mod` (RFC 1574);
//! - no function returns `()` as its error, nor maps an error onto it (C-GOOD-ERR);
//! - a generic reader or writer is taken by value, not by `&mut` (C-RW-VALUE);
//! - each member manifest inherits `publish` and the lints from the workspace, names a
//!   dependency two or more members share through `[workspace.dependencies]`, lists its
//!   external dependencies version-sorted, has a description that does not open with the
//!   package's name, and has no `[[bin]]` that restates a binary auto-discovery finds (the
//!   Cargo book on workspaces and on package layout, and the style guide on `Cargo.toml`);
//! - the frontend crates' dependency edges point one way: the daemon–client contract names
//!   neither side in any dependency table, dev-dependencies included, so the daemon and its
//!   clients never reach each other (the workspace graph in `CONTRIBUTING.md`).
//!
//! Each is a line-level reading, not a lexer or a TOML parser. So a comment trailing code is
//! not measured, since only a lexer tells it from a `//` inside a string, and a reader bound
//! in a `where` clause or across a multi-line signature is not seen. Every input below that
//! must be a hit is built at runtime, so no line of this file is one.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

/// The repository root, reached from this crate the way the `llms.txt` contract
/// reaches it.
pub(crate) const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The traits a reader or writer is bound by.
const IO_TRAITS: &[&str] = &["Read", "Write", "BufRead"];

/// The dependency tables a member manifest may hold.
const DEPENDENCY_TABLES: &[&str] = &["dependencies", "dev-dependencies", "build-dependencies"];

/// The edges the workspace graph forbids: each member manifest, and the workspace packages it
/// never names in any dependency table. Cargo refuses a cycle among normal dependencies only,
/// so a dev-dependency back up the graph would otherwise go unseen.
const FORBIDDEN_EDGES: &[(&str, &[&str])] = &[
    (
        "crates/wire/Cargo.toml",
        &["afkd-plugin-host", "afkd-client", "afkd-app"],
    ),
    (
        "crates/plugin-host/Cargo.toml",
        &["afkd-client", "afkd-app"],
    ),
    (
        "crates/client/Cargo.toml",
        &["afkd-plugin-host", "afkd-app"],
    ),
    ("crates/app/Cargo.toml", &["afkd-client"]),
];

/// Every tracked path under `crates/` that is still in the working tree, repo-relative.
fn tracked(suffix: &str) -> Vec<String> {
    let root = Path::new(REPO_ROOT);
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .arg("crates/")
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {} — the gate needs a git checkout: {}",
        root.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let files: Vec<String> = listing
        .split('\0')
        .filter(|path| path.ends_with(suffix) && root.join(path).is_file())
        .map(str::to_owned)
        .collect();
    assert!(
        files.len() > 10,
        "`git ls-files` listed {} `{suffix}` paths under crates/ — the walk is not reaching \
         the tree",
        files.len()
    );
    files
}

/// Every tracked Rust source under `crates/`, with its text.
pub(crate) fn rust_sources() -> Vec<(String, String)> {
    tracked(".rs")
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(Path::new(REPO_ROOT).join(&path))
                .unwrap_or_else(|e| panic!("cannot read {path}: {e}"));
            (path, text)
        })
        .collect()
}

/// Runs `check` over every Rust source and fails with every hit, each at its path and line.
fn assert_no_hits(check: fn(&str) -> Vec<(usize, String)>, what: &str, fix: &str) {
    let mut hits = Vec::new();
    for (path, text) in rust_sources() {
        for (line, found) in check(&text) {
            hits.push(format!("{path}:{line}: {found}"));
        }
    }
    assert!(hits.is_empty(), "{what}:\n{}\n\n{fix}", hits.join("\n"));
}

/// The code's margin, `max_width` in the repository's `rustfmt.toml`.
fn margin() -> usize {
    let config = std::fs::read_to_string(Path::new(REPO_ROOT).join("rustfmt.toml"))
        .expect("read rustfmt.toml");
    config
        .lines()
        .find_map(|line| line.strip_prefix("max_width"))
        .and_then(|rest| rest.trim().strip_prefix('='))
        .and_then(|value| value.trim().parse().ok())
        .expect("rustfmt.toml sets `max_width`")
}

/// Every line of `text` that is a comment wider than `margin` characters, with its
/// 1-based number and its width.
fn wide_comments(text: &str, margin: usize) -> Vec<(usize, String)> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| line.trim_start().starts_with("//"))
        .filter(|(_, line)| line.chars().count() > margin)
        .map(|(i, line)| (i + 1, format!("{} columns", line.chars().count())))
        .collect()
}

/// Every `//!` line of `text` after the file's opening block of inner docs, line comments,
/// inner attributes and blank lines.
fn inner_docs_past_the_opening(text: &str) -> Vec<(usize, String)> {
    let opening = |line: &str| {
        let line = line.trim();
        line.is_empty() || line.starts_with("//") || line.starts_with("#![")
    };
    let start = text.lines().take_while(|line| opening(line)).count();
    text.lines()
        .enumerate()
        .skip(start)
        .filter(|(_, line)| line.trim_start().starts_with("//!"))
        .map(|(i, line)| (i + 1, line.trim().to_owned()))
        .collect()
}

/// `line` with its whitespace removed, so a check reads one spelling of each shape.
fn squeezed(line: &str) -> String {
    line.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The text between the `<` that opens at `open` and its matching `>`, or `None` when it
/// does not close on this line.
fn angle_body(text: &str, open: usize) -> Option<&str> {
    let mut depth = 0usize;
    for (at, c) in text[open..].char_indices() {
        match c {
            '<' => depth += 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[open + 1..open + at]);
                }
            }
            _ => {}
        }
    }
    None
}

/// The last top-level argument of a comma-separated generic list.
fn last_argument(list: &str) -> &str {
    let mut depth = 0i32;
    let mut start = 0;
    for (at, c) in list.char_indices() {
        match c {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => start = at + 1,
            _ => {}
        }
    }
    &list[start..]
}

/// Every line of `text` that returns `()` as an error type or maps an error onto it.
fn unit_errors(text: &str) -> Vec<(usize, String)> {
    let result = ["Res", "ult<"].concat();
    let unit = ["(", ")"].concat();
    let map_onto_unit = format!("map_err(|_|{unit})");
    text.lines()
        .enumerate()
        .filter(|(_, line)| {
            let line = squeezed(line);
            let returns_unit = line.match_indices(&result).any(|(at, _)| {
                angle_body(&line, at + result.len() - 1)
                    .is_some_and(|args| args.contains(',') && last_argument(args) == unit)
            });
            returns_unit || line.contains(&map_onto_unit)
        })
        .map(|(i, line)| (i + 1, line.trim().to_owned()))
        .collect()
}

/// Whether `rest` opens with one of [`IO_TRAITS`], optionally path-qualified, as a whole word.
fn opens_with_io_trait(rest: &str) -> bool {
    let rest = rest
        .strip_prefix("std::io::")
        .or_else(|| rest.strip_prefix("io::"))
        .unwrap_or(rest);
    IO_TRAITS.iter().any(|name| {
        rest.strip_prefix(name)
            .is_some_and(|after| !after.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    })
}

/// The type parameters a one-line generic list binds to a reader or writer trait.
fn io_type_params(generics: &str) -> Vec<String> {
    generics
        .split(',')
        .filter_map(|param| param.split_once(':'))
        .filter(|(_, bounds)| bounds.split('+').any(opens_with_io_trait))
        .map(|(name, _)| name.to_owned())
        .collect()
}

/// Every line of `text` that takes a reader or writer by `&mut`: an `impl` of one of
/// [`IO_TRAITS`] behind `&mut`, or a type parameter bound by one taken as `&mut R`.
fn readers_by_mut_ref(text: &str) -> Vec<(usize, String)> {
    let mut_impl = ["&mut", "impl"].concat();
    text.lines()
        .enumerate()
        .filter(|(_, line)| {
            let line = squeezed(line);
            let by_impl = line
                .match_indices(&mut_impl)
                .any(|(at, _)| opens_with_io_trait(&line[at + mut_impl.len()..]));
            let by_param = line.find("fn").is_some_and(|fn_at| {
                let open = line[fn_at..].find('<').map(|at| fn_at + at);
                let Some((open, generics)) = open.and_then(|o| Some((o, angle_body(&line, o)?)))
                else {
                    return false;
                };
                let params = &line[open + generics.len() + 2..];
                io_type_params(generics).iter().any(|name| {
                    params
                        .match_indices(&format!(":&mut{name}"))
                        .any(|(at, hit)| {
                            !params[at + hit.len()..]
                                .starts_with(|c: char| c.is_alphanumeric() || c == '_')
                        })
                })
            });
            by_impl || by_param
        })
        .map(|(i, line)| (i + 1, line.trim().to_owned()))
        .collect()
}

/// One manifest read as tables of keys: the table's name, then each key with its line and
/// its value text. A dotted key keeps its dots (`serde.workspace`).
fn tables(text: &str) -> BTreeMap<String, Vec<(String, usize, String)>> {
    let mut tables: BTreeMap<String, Vec<(String, usize, String)>> = BTreeMap::new();
    let mut current = String::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            name.trim_matches(['[', ']']).clone_into(&mut current);
            tables.entry(current.clone()).or_default();
        } else if let Some((key, value)) = line.split_once('=') {
            let entry = (key.trim().to_owned(), i + 1, value.trim().to_owned());
            tables.entry(current.clone()).or_default().push(entry);
        }
    }
    tables
}

/// Each `[[bin]]` of a manifest: its header's line, then each key with its value text.
/// [`tables`] merges every `[[bin]]` into one table, so this reads them apart.
fn bin_tables(text: &str) -> Vec<(usize, BTreeMap<String, String>)> {
    let mut bins: Vec<(usize, BTreeMap<String, String>)> = Vec::new();
    let mut in_bin = false;
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.starts_with('[') {
            in_bin = line == "[[bin]]";
            if in_bin {
                bins.push((i + 1, BTreeMap::new()));
            }
        } else if let (true, Some((key, value))) = (in_bin, line.split_once('=')) {
            if let Some((_, keys)) = bins.last_mut() {
                keys.insert(
                    key.trim().to_owned(),
                    value.trim().trim_matches('"').to_owned(),
                );
            }
        }
    }
    bins
}

/// Whether a `[[bin]]` sets nothing but a name and the path Cargo would find that name at:
/// `src/main.rs` for the package's own name, `src/bin/<name>.rs` or `src/bin/<name>/main.rs`
/// for any name, or no path at all.
fn restates_discovery(package: &str, bin: &BTreeMap<String, String>) -> bool {
    let Some(name) = bin.get("name") else {
        return false;
    };
    let discovered = match bin.get("path").map(String::as_str) {
        None => true,
        Some(path) => {
            (name == package && path == "src/main.rs")
                || path == format!("src/bin/{name}.rs")
                || path == format!("src/bin/{name}/main.rs")
        }
    };
    discovered && bin.keys().all(|key| key == "name" || key == "path")
}

/// A dependency entry's crate name and whether it is inherited from the workspace.
fn dependency(key: &str, value: &str) -> (String, bool) {
    match key.strip_suffix(".workspace") {
        Some(name) => (name.to_owned(), value == "true"),
        None => (key.to_owned(), squeezed(value).contains("workspace=true")),
    }
}

/// Whether `name` is a dependency of the workspace's own.
fn is_own(name: &str) -> bool {
    name == "afkd" || name.starts_with("afkd-")
}

/// Every dependency of the member manifests `members` (path, text) that `forbidden` rules out,
/// each at its path and line. A manifest `forbidden` names that `members` lacks is a fault too,
/// so a renamed crate cannot slip its row.
fn edge_faults(members: &[(String, String)], forbidden: &[(&str, &[&str])]) -> Vec<String> {
    let mut faults = Vec::new();
    for (path, banned) in forbidden {
        let Some((_, text)) = members.iter().find(|(member, _)| member == path) else {
            faults.push(format!("{path}: no such member manifest"));
            continue;
        };
        let tables = tables(text);
        for table in DEPENDENCY_TABLES {
            for (key, line, value) in tables.get(*table).into_iter().flatten() {
                let (name, _) = dependency(key, value);
                if banned.contains(&name.as_str()) {
                    faults.push(format!(
                        "{path}:{line}: `{name}` in `[{table}]` points back up the graph"
                    ));
                }
            }
        }
    }
    faults
}

/// Every departure of the member manifests `members` (path, text) from the workspace's
/// rules, each at its path and line.
fn manifest_faults(members: &[(String, String)]) -> Vec<String> {
    let mut faults = Vec::new();
    let mut named: BTreeMap<String, Vec<(String, usize, bool)>> = BTreeMap::new();
    for (path, text) in members {
        let tables = tables(text);
        let key = |table: &str, key: &str| {
            tables
                .get(table)
                .and_then(|keys| keys.iter().find(|(k, _, _)| k == key))
        };
        if key("lints", "workspace").is_none_or(|(_, _, value)| value != "true") {
            faults.push(format!("{path}: `[lints]` lacks `workspace = true`"));
        }
        if key("package", "publish.workspace").is_none_or(|(_, _, value)| value != "true") {
            faults.push(format!(
                "{path}: `[package]` lacks `publish.workspace = true`"
            ));
        }
        let name = key("package", "name").map(|(_, _, value)| value.trim_matches('"'));
        if let (Some(name), Some((_, line, description))) = (name, key("package", "description")) {
            let description = description.trim_start_matches('"').to_ascii_lowercase();
            if description.starts_with(&name.to_ascii_lowercase()) {
                faults.push(format!(
                    "{path}:{line}: the description opens with the package's name `{name}`"
                ));
            }
        }
        for (line, bin) in bin_tables(text) {
            if name.is_some_and(|name| restates_discovery(name, &bin)) {
                faults.push(format!(
                    "{path}:{line}: `[[bin]]` restates a binary auto-discovery finds"
                ));
            }
        }
        for table in DEPENDENCY_TABLES {
            let Some(entries) = tables.get(*table) else {
                continue;
            };
            let external: Vec<(String, usize)> = entries
                .iter()
                .map(|(key, line, value)| (dependency(key, value).0, *line))
                .filter(|(name, _)| !is_own(name))
                .collect();
            for pair in external.windows(2) {
                if pair[1].0 < pair[0].0 {
                    faults.push(format!(
                        "{path}:{}: `{}` sorts before `{}` in `[{table}]`",
                        pair[1].1, pair[1].0, pair[0].0
                    ));
                }
            }
            for (key, line, value) in entries {
                let (name, inherited) = dependency(key, value);
                named
                    .entry(name)
                    .or_default()
                    .push((path.clone(), *line, inherited));
            }
        }
    }
    for (name, uses) in named {
        let members: std::collections::BTreeSet<&String> =
            uses.iter().map(|(path, _, _)| path).collect();
        if members.len() < 2 {
            continue;
        }
        for (path, line, _) in uses.iter().filter(|(_, _, inherited)| !inherited) {
            faults.push(format!(
                "{path}:{line}: `{name}`, which {} members name, is not `.workspace = true`",
                members.len()
            ));
        }
    }
    faults
}

#[test]
fn every_full_line_comment_fits_the_margin() {
    let margin = margin();
    let mut hits = Vec::new();
    for (path, text) in rust_sources() {
        for (line, width) in wide_comments(&text, margin) {
            hits.push(format!("{path}:{line}: {width}"));
        }
    }
    assert!(
        hits.is_empty(),
        "comments wider than rustfmt.toml's max_width of {margin}:\n{}\n\nRewrap them at a \
         word boundary: code and comments share one margin (docs/agents/10-code.md \
         § Comments).",
        hits.join("\n")
    );
}

#[test]
fn inner_doc_comments_open_a_file_only() {
    assert_no_hits(
        inner_docs_past_the_opening,
        "`//!` lines past a file's opening block",
        "Document an inline module with `///` above its `mod` line, before its attributes \
         (RFC 1574; docs/agents/10-code.md § Documentation).",
    );
}

#[test]
fn no_function_returns_a_unit_error() {
    assert_no_hits(
        unit_errors,
        "functions whose error is `()`",
        "Return the error the caller can read, `io::Result<T>` or a type of its own \
         (C-GOOD-ERR; docs/agents/10-code.md § Types, traits and errors).",
    );
}

#[test]
fn readers_and_writers_are_taken_by_value() {
    assert_no_hits(
        readers_by_mut_ref,
        "readers or writers taken by `&mut`",
        "Take `impl Read`/`R: Read` by value: a caller holding one passes `&mut reader`, \
         since `&mut R` reads too (C-RW-VALUE; docs/agents/10-code.md § Types, traits \
         and errors).",
    );
}

#[test]
fn member_manifests_inherit_from_the_workspace() {
    let members: Vec<(String, String)> = tracked("Cargo.toml")
        .into_iter()
        .filter(|path| path.matches('/').count() == 2)
        .map(|path| {
            let text = std::fs::read_to_string(Path::new(REPO_ROOT).join(&path))
                .unwrap_or_else(|e| panic!("cannot read {path}: {e}"));
            (path, text)
        })
        .collect();
    assert!(
        members
            .iter()
            .any(|(path, _)| path == "crates/cli/Cargo.toml"),
        "the member manifests were not found: {members:?}"
    );
    let faults = manifest_faults(&members);
    assert!(
        faults.is_empty(),
        "member manifests that depart from the workspace:\n{}\n\nSee \
         docs/agents/10-code.md § Project layout.",
        faults.join("\n")
    );
}

#[test]
fn crate_edges_point_one_way() {
    let members: Vec<(String, String)> = FORBIDDEN_EDGES
        .iter()
        .map(|(path, _)| {
            let text = std::fs::read_to_string(Path::new(REPO_ROOT).join(path))
                .unwrap_or_else(|e| panic!("cannot read {path}: {e}"));
            ((*path).to_owned(), text)
        })
        .collect();
    let faults = edge_faults(&members, FORBIDDEN_EDGES);
    assert!(
        faults.is_empty(),
        "dependencies the workspace graph forbids:\n{}\n\nThe plugin host sits below the \
         daemon, and the daemon and its clients share `afkd-wire` and never name each other; \
         see the workspace graph in CONTRIBUTING.md.",
        faults.join("\n")
    );
}

#[test]
fn a_wide_comment_is_measured_in_characters() {
    let wide = format!("    // {}", "x".repeat(94));
    let fits = format!("    /// {}é日{}", "y".repeat(40), "z".repeat(50));
    assert_eq!(fits.chars().count(), 100);
    let code = format!("let s = \"{}\"; // {}", "a".repeat(60), "b".repeat(60));
    let text = [wide.as_str(), &fits, &code, "", "//"].join("\n");
    assert_eq!(wide_comments(&text, 100), [(1, "101 columns".to_owned())]);
}

#[test]
fn an_inner_doc_in_a_module_block_is_found_and_the_opening_is_not() {
    let inner = ["//", "!"].concat();
    let text = format!(
        "{inner} The crate.\n{inner}\n// A note.\n#![allow(dead_code)]\n\nuse std::io;\n\n\
         #[cfg(test)]\nmod tests {{\n    {inner} The tests.\n}}\n"
    );
    assert_eq!(
        inner_docs_past_the_opening(&text),
        [(10, format!("{inner} The tests."))]
    );
    assert_eq!(inner_docs_past_the_opening(""), [] as [(usize, String); 0]);
}

#[test]
fn a_unit_error_is_found_in_any_spacing() {
    let result = ["Res", "ult"].concat();
    let unit = ["( ", ")"].concat();
    let hits = [
        format!("fn f() -> {result}<(), ()> {{"),
        format!("fn f() -> {result}<Vec<u8>,( )> {{"),
        format!("    ctl: {result}<Control, ()>,"),
        format!("    .map_err(|_| {unit});"),
    ];
    for hit in &hits {
        assert_eq!(unit_errors(hit).len(), 1, "{hit}");
    }
    for miss in [
        "fn f() -> io::Result<()> {".to_owned(),
        format!("fn f() -> {result}<(), String> {{"),
        format!("fn f() -> {result}<BTreeMap<String, ()>, Error> {{"),
        "    .map_err(|_| Error::Gone);".to_owned(),
    ] {
        assert!(unit_errors(&miss).is_empty(), "{miss}");
    }
}

#[test]
fn a_reader_by_mut_ref_is_found_and_by_value_is_not() {
    let by_ref = ["&", "mut "].concat();
    for hit in [
        format!("fn f(input: {by_ref}impl io::BufRead) {{"),
        format!("fn f(out: {by_ref}impl std::io::Write, n: u8) {{"),
        format!("fn f<R: BufRead>(reader: {by_ref}R, line: &mut String) {{"),
        format!("pub(crate) fn w<W: Write + Send, T>(w: {by_ref}W, t: &T) {{"),
    ] {
        assert_eq!(readers_by_mut_ref(&hit).len(), 1, "{hit}");
    }
    for miss in [
        "fn f(mut input: impl BufRead) {".to_owned(),
        format!("fn f(b: {by_ref}impl Writer) {{"),
        format!("fn f<R: BufRead>(reader: R, line: {by_ref}Rope) {{"),
        format!("fn f<T: Clone>(t: {by_ref}T) {{"),
        format!("fn f(w: {by_ref}dyn FnMut(&Frame)) {{"),
    ] {
        assert!(readers_by_mut_ref(&miss).is_empty(), "{miss}");
    }
}

#[test]
fn a_member_manifest_that_departs_is_named_at_its_line() {
    let member = |name: &str, deps: &str| {
        format!(
            "[package]\nname = \"{name}\"\nversion.workspace = true\npublish.workspace = \
             true\ndescription = \"Turns 日本語 tasks into changes.\"\n\n[lints]\nworkspace = \
             true\n\n[dependencies]\nafkd-lang.workspace = true\n{deps}\n"
        )
    };
    let clean = [
        (
            "crates/a/Cargo.toml".to_owned(),
            member(
                "afkd-a",
                "serde = { workspace = true, features = [\"derive\"] }",
            ),
        ),
        (
            "crates/b/Cargo.toml".to_owned(),
            member("afkd-b", "anyhow = \"1\"\nserde.workspace = true"),
        ),
    ];
    assert_eq!(manifest_faults(&clean), Vec::<String>::new());

    let with_bin = |bin: &str| {
        [(
            "crates/cli/Cargo.toml".to_owned(),
            format!(
                "{}
[[bin]]
{bin}
",
                member("afkd", "")
            ),
        )]
    };
    for kept in [
        "name = \"afkd\"\npath = \"src/cli.rs\"",
        "name = \"afkd-trace\"\npath = \"tools/trace.rs\"",
        "name = \"afkd\"\nrequired-features = [\"tui\"]",
        "name = \"afkd\"\npath = \"src/main.rs\"\ntest = false",
    ] {
        assert_eq!(
            manifest_faults(&with_bin(kept)),
            Vec::<String>::new(),
            "{kept}"
        );
    }
    for restated in [
        "name = \"afkd\"\npath = \"src/main.rs\"",
        "path = \"src/main.rs\"\nname = \"afkd\"",
        "name = \"afkd\"",
        "name = \"afkd-trace\"\npath = \"src/bin/afkd-trace.rs\"",
        "name = \"日本語\"\npath = \"src/bin/日本語/main.rs\"",
    ] {
        assert_eq!(
            manifest_faults(&with_bin(restated)),
            ["crates/cli/Cargo.toml:14: `[[bin]]` restates a binary auto-discovery finds"],
            "{restated}"
        );
    }

    let departing = [
        (
            "crates/a/Cargo.toml".to_owned(),
            member("afkd-a", "tempfile = \"3\"\nserde_json = \"1\""),
        ),
        (
            "crates/b/Cargo.toml".to_owned(),
            member("afkd-b", "tempfile.workspace = true")
                .replace("Turns 日本語", "afkd-b turns")
                .replace("publish.workspace = true\n", "")
                .replace("[lints]\nworkspace = true", "[lints]"),
        ),
    ];
    assert_eq!(
        manifest_faults(&departing),
        [
            "crates/a/Cargo.toml:13: `serde_json` sorts before `tempfile` in `[dependencies]`",
            "crates/b/Cargo.toml: `[lints]` lacks `workspace = true`",
            "crates/b/Cargo.toml: `[package]` lacks `publish.workspace = true`",
            "crates/b/Cargo.toml:4: the description opens with the package's name `afkd-b`",
            "crates/a/Cargo.toml:12: `tempfile`, which 2 members name, is not \
             `.workspace = true`",
        ]
    );
}

#[test]
fn a_dependency_against_the_graph_is_named_at_its_line() {
    let wire = |dev: &str| {
        (
            "crates/wire/Cargo.toml".to_owned(),
            format!(
                "[package]\nname = \"afkd-wire\"\n\n[dependencies]\nafkd-engine.workspace = \
                 true\nserde.workspace = true\n\n[dev-dependencies]\n{dev}\n"
            ),
        )
    };
    let forbidden: &[(&str, &[&str])] = &[("crates/wire/Cargo.toml", &["afkd-app", "afkd-日本"])];
    assert_eq!(
        edge_faults(&[wire("tempfile.workspace = true")], forbidden),
        Vec::<String>::new()
    );
    for dev in [
        "afkd-app.workspace = true",
        "afkd-app = { workspace = true, features = [\"testutil\"] }",
        "afkd-app = { path = \"../app\" }",
    ] {
        assert_eq!(
            edge_faults(&[wire(dev)], forbidden),
            ["crates/wire/Cargo.toml:9: `afkd-app` in `[dev-dependencies]` points back up the graph"],
            "{dev}"
        );
    }
    assert_eq!(
        edge_faults(&[wire("afkd-日本.workspace = true")], forbidden),
        ["crates/wire/Cargo.toml:9: `afkd-日本` in `[dev-dependencies]` points back up the graph"]
    );
    assert_eq!(
        edge_faults(&[], forbidden),
        ["crates/wire/Cargo.toml: no such member manifest"]
    );
}
