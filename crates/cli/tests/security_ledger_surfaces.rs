//! The security ledger's inventory contract: **the two `Surface` columns of
//! `docs/security-review.md` name every crate under `crates/`, and name only code that
//! exists.**
//!
//! The ledger's Convention says its *Done* and *Remaining* tables together are the whole
//! product, and that a reader checks that by reading the `Surface` cells against
//! `ls crates`. Crates are split, renamed and moved out, so this test does that reading.
//!
//! A cell names code in backticks, and only some backticked tokens are names. Each one is
//! read by this grammar, with the parentheses outside backticks tracked:
//!
//! - a **`crates/…` path** must exist, and names the crate it starts with;
//! - a **`<crate>/<file>.rs` pair** must exist as `crates/<crate>/src/<file>.rs`;
//! - a **bare lower-case word** outside parentheses is a **crate**, and must be a directory
//!   under `crates/`, unless it is a Rust keyword (`unsafe`), which Cargo refuses as a
//!   package name;
//! - a **`.rs` file** inside the parentheses that follow a crate is that crate's
//!   `src/<file>.rs`, and anywhere else it is a file without its crate, which is refused;
//! - anything else (a word inside parentheses, a path that is not Rust source, a dotted
//!   file, an `@…` or `::` token) names no code and is skipped.
//!
//! So a backticked name in a cell always means "this is in the repo". Code that was
//! removed, or moved out to another repository, is written in plain text. A word that is
//! not a crate goes inside a crate's parentheses or out of backticks.

use std::path::Path;

/// The repository root, reached from this crate the way the `llms.txt` contract
/// reaches it.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The ledger, repo-relative.
const LEDGER: &str = "docs/security-review.md";

/// Rust's strict keywords: a bare word that is one names code, never a crate.
const KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use",
    "where", "while",
];

/// One row of a `Surface` table.
#[derive(Debug, PartialEq, Eq)]
struct Row {
    /// The row's bold title, for messages.
    title: String,
    /// The whole first cell, title included.
    surface: String,
}

/// One name a `Surface` cell gives.
#[derive(Debug, PartialEq, Eq)]
enum Name {
    /// A crate, by its directory under `crates/`.
    Crate(String),
    /// A repo-relative path under `crates/`.
    Path(String),
    /// A source file of a crate, as `src/<file>`.
    File { krate: String, file: String },
    /// A `.rs` file given without its crate.
    Crateless(String),
}

/// What the ledger gets wrong against the tree.
#[derive(Debug, Default, PartialEq, Eq)]
struct Faults {
    /// Each crate directory no row names.
    uncovered: Vec<String>,
    /// One line per name that is not in the tree.
    missing: Vec<String>,
}

/// The rows of each `Surface` table in `ledger`, one `Vec` per table. A table starts at a
/// line that begins `| Surface |` and runs to the first line that does not begin `|`.
fn surface_rows(ledger: &str) -> Vec<Vec<Row>> {
    let mut tables = Vec::new();
    let mut lines = ledger.lines();
    while let Some(line) = lines.next() {
        if !line.starts_with("| Surface |") {
            continue;
        }
        let rows = lines
            .by_ref()
            .take_while(|line| line.starts_with('|'))
            .filter(|line| !line.starts_with("|---"))
            .map(|line| {
                let surface = line.split('|').nth(1).unwrap_or_default().trim().to_owned();
                let title = surface
                    .strip_prefix("**")
                    .and_then(|rest| rest.split_once("**"))
                    .map_or_else(String::new, |(title, _)| title.to_owned());
                Row { title, surface }
            })
            .collect();
        tables.push(rows);
    }
    tables
}

/// Whether `token` is a bare word a crate directory could be named.
fn is_bare_word(token: &str) -> bool {
    let mut chars = token.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Every name `surface` gives, in order, read by the grammar in this file's opening block.
fn names(surface: &str) -> Vec<Name> {
    let mut names = Vec::new();
    let mut depth = 0usize;
    // The crate whose parentheses are open, and the crate just closed at depth 0 whose
    // parentheses a `(` would open.
    let mut group: Option<String> = None;
    let mut pending: Option<String> = None;
    let mut chars = surface.chars();
    while let Some(c) = chars.next() {
        match c {
            '`' => {
                let token: String = chars.by_ref().take_while(|&c| c != '`').collect();
                pending = None;
                if let Some(name) = classify(&token, depth, group.as_deref()) {
                    if let Name::Crate(krate) = &name {
                        pending = Some(krate.clone());
                    }
                    names.push(name);
                }
            }
            '(' => {
                if depth == 0 {
                    group = pending.take();
                }
                depth += 1;
            }
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    group = None;
                }
                pending = None;
            }
            c if c.is_whitespace() => {}
            _ => pending = None,
        }
    }
    names
}

/// The name one backticked `token` gives at paren `depth`, inside `group`'s parentheses
/// when a crate opened the ones it is in, or `None` when it names no code.
fn classify(token: &str, depth: usize, group: Option<&str>) -> Option<Name> {
    if token.starts_with("crates/") {
        return Some(Name::Path(token.trim_end_matches('/').to_owned()));
    }
    if Path::new(token).extension().is_none_or(|ext| ext != "rs") {
        let bare = depth == 0 && is_bare_word(token) && !KEYWORDS.contains(&token);
        return bare.then(|| Name::Crate(token.to_owned()));
    }
    if let Some((krate, file)) = token.split_once('/') {
        return Some(Name::File {
            krate: krate.to_owned(),
            file: file.to_owned(),
        });
    }
    Some(match group {
        Some(krate) => Name::File {
            krate: krate.to_owned(),
            file: token.to_owned(),
        },
        None => Name::Crateless(token.to_owned()),
    })
}

/// What `rows` get wrong against `crates`, the directories under `crates/`, with `exists`
/// telling whether a repo-relative path is in the tree.
fn check(rows: &[Row], crates: &[String], exists: impl Fn(&str) -> bool) -> Faults {
    let mut named = Vec::new();
    let mut missing = Vec::new();
    for row in rows {
        let title = &row.title;
        for name in names(&row.surface) {
            match name {
                Name::Crate(krate) => {
                    if !crates.contains(&krate) {
                        missing.push(format!("{title}: `{krate}` is not a crate under crates/"));
                    }
                    named.push(krate);
                }
                Name::Path(path) => {
                    if !exists(&path) {
                        missing.push(format!("{title}: `{path}` does not exist"));
                    }
                    named.extend(path.split('/').nth(1).map(str::to_owned));
                }
                Name::File { krate, file } => {
                    let path = format!("crates/{krate}/src/{file}");
                    if !exists(&path) {
                        missing.push(format!("{title}: `{krate}`'s `{file}` is not {path}"));
                    }
                    named.push(krate);
                }
                Name::Crateless(file) => {
                    missing.push(format!("{title}: `{file}` names no crate"));
                }
            }
        }
    }
    let uncovered = crates
        .iter()
        .filter(|krate| !named.contains(krate))
        .cloned()
        .collect();
    Faults { uncovered, missing }
}

/// The crate directories under `crates/`, each one holding a `Cargo.toml`, sorted.
fn crate_dirs(root: &Path) -> Vec<String> {
    let dir = root.join("crates");
    let entries =
        std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("cannot list {}: {e}", dir.display()));
    let mut crates: Vec<String> = entries
        .map(|entry| entry.expect("a readable crates/ entry").path())
        .filter(|path| path.join("Cargo.toml").is_file())
        .filter_map(|path| Some(path.file_name()?.to_str()?.to_owned()))
        .collect();
    crates.sort();
    crates
}

#[test]
fn the_ledger_names_every_crate_and_only_what_exists() {
    let root = Path::new(REPO_ROOT);
    let ledger = std::fs::read_to_string(root.join(LEDGER))
        .unwrap_or_else(|e| panic!("cannot read {LEDGER}: {e}"));
    let tables = surface_rows(&ledger);
    assert_eq!(
        tables.len(),
        2,
        "{LEDGER} should hold two `| Surface |` tables, Done and Remaining"
    );
    assert!(
        tables.iter().all(|rows| !rows.is_empty()),
        "a `Surface` table in {LEDGER} has no rows"
    );
    let crates = crate_dirs(root);
    assert!(
        crates.contains(&"cli".to_owned()),
        "crates/ lists {crates:?} but not cli — the walk is not reaching the tree"
    );

    let rows: Vec<Row> = tables.into_iter().flatten().collect();
    let faults = check(&rows, &crates, |path| root.join(path).exists());
    assert_eq!(
        faults,
        Faults::default(),
        "{LEDGER}'s `Surface` cells drift from crates/.\n\nCrates no row names:\n{}\n\nNames \
         that are not in the tree:\n{}\n\nPoint each cell at where its code lives now; write \
         code that was removed or moved out of the repo in plain text, without backticks.",
        faults.uncovered.join("\n"),
        faults.missing.join("\n")
    );
}

#[test]
fn stale_cells_are_caught() {
    let rows = [
        Row {
            title: "Control plane".to_owned(),
            surface: "**Control plane** — `app` (`host.rs`, `proto.rs`), `config` (the \
                      `bind`/`top` blocks)"
                .to_owned(),
        },
        Row {
            title: "Secrets".to_owned(),
            surface: "**Secrets** — `forge/http.rs`, `logfile.rs`, the `unsafe` blocks, \
                      `tools/` (`install`)"
                .to_owned(),
        },
        Row {
            title: "Supply chain".to_owned(),
            surface: "**Supply chain** — `Cargo.lock`, `config-derive` (a proc-macro), \
                      `crates/xtask`, `crates/gone`"
                .to_owned(),
        },
    ];
    let crates = ["app", "drive", "lang-derive", "xtask"].map(str::to_owned);
    let files = ["crates/xtask", "crates/app/src/host.rs"];
    let faults = check(&rows, &crates, |path| files.contains(&path));
    assert_eq!(
        faults,
        Faults {
            uncovered: vec!["drive".to_owned(), "lang-derive".to_owned()],
            missing: [
                "Control plane: `app`'s `proto.rs` is not crates/app/src/proto.rs",
                "Control plane: `config` is not a crate under crates/",
                "Secrets: `forge`'s `http.rs` is not crates/forge/src/http.rs",
                "Secrets: `logfile.rs` names no crate",
                "Supply chain: `config-derive` is not a crate under crates/",
                "Supply chain: `crates/gone` does not exist",
            ]
            .map(str::to_owned)
            .to_vec(),
        },
        "the grammar reads a drifted cell wrong"
    );
}

#[test]
fn names_follows_a_crates_parentheses_only() {
    assert_eq!(
        names(
            "**Joined** — `app` (`cloud.rs`'s policy, `headless.rs`'s `MachineSide::install`), \
             `plugin-host` (`configload::missing_plugins`), `lang` (a pack (nested), \
             `package.rs`), `claude`/`codex`, `engine/sync.rs`, `@{env:…}`, `conf/_headers`"
        ),
        vec![
            Name::Crate("app".to_owned()),
            Name::File {
                krate: "app".to_owned(),
                file: "cloud.rs".to_owned()
            },
            Name::File {
                krate: "app".to_owned(),
                file: "headless.rs".to_owned()
            },
            Name::Crate("plugin-host".to_owned()),
            Name::Crate("lang".to_owned()),
            Name::File {
                krate: "lang".to_owned(),
                file: "package.rs".to_owned()
            },
            Name::Crate("claude".to_owned()),
            Name::Crate("codex".to_owned()),
            Name::File {
                krate: "engine".to_owned(),
                file: "sync.rs".to_owned()
            },
        ],
        "a cell's names, in order"
    );
    // A `.rs` file in parentheses no crate opened has no crate.
    assert_eq!(
        names("`tools/` (`install.rs`), the `unsafe` (`x.rs`)"),
        vec![
            Name::Crateless("install.rs".to_owned()),
            Name::Crateless("x.rs".to_owned()),
        ],
        "parentheses after a non-crate token"
    );
}

#[test]
fn surface_rows_reads_both_tables_and_nothing_else() {
    let ledger = "\
# Ledger

| Boundary | Who |
|---|---|
| **Socket** — `app` | the operator |

| Surface | Date | Verdict |
|---|---|---|
| **Control plane** — `app` (`host.rs`) | 2026-09-05 | **sound** |
| **Webhook** — `system/webhook.rs` | 2026-09-05 | **sound** |

Prose between the tables, with a | pipe.

| Surface | Why not yet |
|---|---|
| **Secrets** — `tui` | **not audited.** |
";
    let row = |title: &str, surface: &str| Row {
        title: title.to_owned(),
        surface: surface.to_owned(),
    };
    assert_eq!(
        surface_rows(ledger),
        vec![
            vec![
                row("Control plane", "**Control plane** — `app` (`host.rs`)"),
                row("Webhook", "**Webhook** — `system/webhook.rs`"),
            ],
            vec![row("Secrets", "**Secrets** — `tui`")],
        ],
        "only the `Surface` tables' first cells"
    );
}
