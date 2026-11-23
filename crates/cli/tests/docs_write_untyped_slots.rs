//! The slot-head contract: **the manual and the examples write a slot's head without the types
//! its kind fixes** (reference §10.3).
//!
//! A slot written in place takes each parameter's type from its kind or its schema, so the
//! manual writes `on_run proc(run) { … }`, and a typed head drifting back would teach the long
//! form again. This gate reads every page of `docs/` but the records ([`is_record`]), the root
//! `README.md` and `llms.txt`, the examples and the first-run config, and refuses a slot head
//! that writes a parameter's type: a setting key, then ` proc(`, then a `name:` among the
//! parameters, in code and in a code span alike, but for the heads that show a written type on
//! purpose ([`TYPED_ON_PURPOSE`]). A declared proc, `name :: proc(x: T)`, a proc type,
//! `f: proc(x: T)`, and `-> proc(x: T)` write their types and are no slot heads.
//!
//! Out of scope: the test fixtures, which load either form; the records, which keep the
//! language as it was when they were written; and the spec's §22 ([`SPEC_LEDGER`]), whose rows
//! record each decision as it was made. The spec's sections after §22 are read.

use std::path::Path;
use std::process::Command;

/// The repository root.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The files read beside the tracked pages of `docs/` and `examples/`.
const ROOT_FILES: &[&str] = &[
    "README.md",
    "llms.txt",
    "crates/app/assets/default-config.afk",
];

/// The spec, whose decision ledger is skipped.
const SPEC: &str = "docs/lang-v2.md";

/// The heading the spec's decision ledger opens on; it runs to the next `## ` heading.
const SPEC_LEDGER: &str = "## 22. Decisions made in this spec";

/// Slot heads written with a type on purpose, as `(path, head)`: each is allowed in its own file
/// only, and must still be there.
const TYPED_ON_PURPOSE: &[(&str, &str)] = &[
    // The spec's rule that a written type must be the kind's, shown with one.
    ("docs/lang-v2.md", "on_run proc(run, changes: list[str])"),
    // The reference's rendered error for a written type other than the kind's.
    (
        "docs/language/reference.md",
        "on_run proc(run, changes: list[int])",
    ),
];

/// Words that stand before ` proc(` in a message or a sentence, never as a slot's key.
const NOT_KEYS: &[&str] = &[
    "a", "an", "and", "as", "each", "every", "expected", "found", "in", "is", "its", "not", "of",
    "or", "return", "returns", "takes", "the", "to", "type", "with",
];

/// Whether the page at `path` under `docs/` is a record of the past, read by no gate here: an
/// ADR, the archive, or a dated review.
fn is_record(path: &str) -> bool {
    path.starts_with("docs/adr/")
        || path.starts_with("docs/archive/")
        || path.ends_with("-review.md")
}

/// The slot heads in `line` that write a parameter's type, each as written.
fn typed_heads(line: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = line[from..].find(" proc(").map(|i| from + i) {
        from = at + " proc(".len();
        let key_start = line[..at]
            .rfind(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
            .map_or(0, |i| i + 1);
        let key = &line[key_start..at];
        let before = line[..key_start].chars().next_back();
        let is_key = key.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
            && !NOT_KEYS.contains(&key)
            && !before.is_some_and(|c| c.is_alphanumeric() || ":.>-_".contains(c));
        if !is_key {
            continue;
        }
        let Some(close) = closing_paren(line, from - 1) else {
            continue;
        };
        if writes_a_type(&line[from..close]) {
            found.push(&line[key_start..=close]);
        }
    }
    found
}

/// The index of the `)` that closes the `(` at `open` in `line`, if it closes on the line.
fn closing_paren(line: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in line.char_indices().skip_while(|&(i, _)| i < open) {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether a parameter list writes a type: a `:` outside any bracket.
fn writes_a_type(params: &str) -> bool {
    let mut depth = 0usize;
    for c in params.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ':' if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

/// The typed slot heads in `text`, the file at `path`, each with its line's 1-based number, but
/// for the spec's decision ledger.
fn typed_lines<'t>(path: &str, text: &'t str) -> Vec<(usize, &'t str)> {
    let mut in_ledger = false;
    let mut found = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if path == SPEC && line.starts_with("## ") {
            in_ledger = line.starts_with(SPEC_LEDGER);
        }
        if !in_ledger {
            found.extend(typed_heads(line).into_iter().map(|head| (index + 1, head)));
        }
    }
    found
}

/// The tracked pages of `docs/` but the records, and the tracked `.afk` and `.md` files under
/// `examples/`.
fn tracked_pages(root: &Path) -> Vec<String> {
    let output = Command::new("git")
        .current_dir(root)
        .args(["ls-files", "-z", "docs", "examples"])
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {}: {}",
        root.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let pages: Vec<String> = listing
        .split('\0')
        .filter(|p| {
            let extension = Path::new(p).extension();
            extension.is_some_and(|e| e == "md")
                || (p.starts_with("examples/") && extension.is_some_and(|e| e == "afk"))
        })
        .filter(|p| !is_record(p))
        .map(str::to_owned)
        .collect();
    for page in [SPEC, "docs/language/reference.md", "examples/README.md"] {
        assert!(
            pages.iter().any(|p| p == page),
            "`git ls-files docs examples` gave {} pages but not {page}",
            pages.len()
        );
    }
    pages
}

#[test]
fn the_manual_and_the_examples_write_slot_heads_without_types() {
    let root = Path::new(REPO_ROOT);
    let mut paths: Vec<String> = ROOT_FILES.iter().map(|&p| p.to_owned()).collect();
    paths.extend(tracked_pages(root));
    let mut offending = Vec::new();
    let mut allowed_seen = vec![false; TYPED_ON_PURPOSE.len()];
    for path in &paths {
        let text = std::fs::read_to_string(root.join(path))
            .unwrap_or_else(|e| panic!("cannot read {path}: {e}"));
        for (number, head) in typed_lines(path, &text) {
            let allowed = TYPED_ON_PURPOSE
                .iter()
                .position(|&(p, h)| p == path && h == head);
            match allowed {
                Some(i) => allowed_seen[i] = true,
                None => offending.push(format!("{path}:{number}: {head}")),
            }
        }
    }
    assert!(
        offending.is_empty(),
        "{} slot heads write the types their kind fixes; write each parameter's name alone, as \
         in on_run proc(run) {{ … }}:\n{}",
        offending.len(),
        offending.join("\n")
    );
    let gone: Vec<String> = TYPED_ON_PURPOSE
        .iter()
        .zip(&allowed_seen)
        .filter(|(_, seen)| !**seen)
        .map(|((path, head), _)| format!("{path}: {head}"))
        .collect();
    assert!(
        gone.is_empty(),
        "heads allowed to write a slot's types are no longer there; drop them from \
         TYPED_ON_PURPOSE:\n{}",
        gone.join("\n")
    );
}

#[test]
fn a_typed_slot_head_is_found_and_nothing_else_is() {
    assert_eq!(
        typed_heads("  on_run proc(run: afkd.Run, changes: list[str]) {"),
        ["on_run proc(run: afkd.Run, changes: list[str])"]
    );
    assert_eq!(
        typed_heads("A hook such as `on_done proc(run, card: kanban.Card, outcome)` mixes them."),
        ["on_done proc(run, card: kanban.Card, outcome)"]
    );
    assert_eq!(
        typed_heads("// pick proc(hosts: list[str]) { … } and on_stop proc() { … } — 日本 ✓"),
        ["pick proc(hosts: list[str])"]
    );
    for clean in [
        "  on_run proc(run, changes) {",
        "  on_start proc() {",
        "build :: proc(run: afkd.Run, dir: str) {",
        "  check: proc(dir: str) -> bool,",
        "make :: proc() -> proc(x: int) -> bool { ... }",
        "`on_run under service(manual) is proc(run: afkd.Run), found proc(run: afkd.Run, dry: bool)`",
        "an unclosed on_run proc(run: afkd.Run",
        "",
    ] {
        assert_eq!(typed_heads(clean), Vec::<&str>::new(), "{clean}");
    }
}

#[test]
fn only_the_specs_ledger_is_skipped() {
    let spec = "## 21. Checklist\n  on_run proc(run: afkd.Run) {\n## 22. Decisions made in this \
                spec\n| 111 | `pick proc(xs: list[str]) { … }` |\n## 23. Parked items\n## 24. \
                Complete example\n  on_done proc(run: afkd.Run, card: kanban.Card) {\n";
    let lines: Vec<usize> = typed_lines(SPEC, spec).iter().map(|&(n, _)| n).collect();
    assert_eq!(
        lines,
        [2, 7],
        "the heads before and after §22 are read, the ledger's are not"
    );
    // Another page has no ledger: a heading of that name there skips nothing.
    let page = "## 22. Decisions made in this spec\n  on_run proc(run: afkd.Run) {\n";
    let lines: Vec<usize> = typed_lines("docs/concepts.md", page)
        .iter()
        .map(|&(n, _)| n)
        .collect();
    assert_eq!(lines, [2], "only the spec has a ledger");
}
