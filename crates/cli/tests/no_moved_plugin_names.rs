//! The moved-plugin contract: **outside the docs, nothing in the afkd repository names a
//! plugin it no longer ships.**
//!
//! Two groups of plugins moved out to the afkd-plugins repository: the four trackers
//! afkd once built in, and the `@afkd/` dashboard companion first written here (its
//! name is `web-` joined to `top`, never spelled whole in this file). The rule
//! for that move is that the core does not name them or describe their logic — not in
//! code, not in comments, not in tests, fixtures or tools. A test that needs an
//! arbitrary plugin word uses a made-up one (`kanban`); a comment that explained a
//! decision by pointing at one of them explains the behaviour instead.
//!
//! The walk covers every file `git ls-files` lists, so a new crate, tool or fixture is
//! in scope the day it is tracked. What is exempt, and why:
//!
//! - the **docs** (`docs/`, and the root `llms.txt` and `README.md`), which may show how
//!   to set one of these plugins up and keep the ADR history that records the move;
//! - the **CI** (`.github/`), whose workflow syntax spells the hosting word and cannot
//!   avoid it;
//! - the **hosting forms** ([`HOST_FORMS`]): afkd is hosted where one of the names
//!   lives, so a repository or release URL is where afkd is, not a tracker mention.
//!
//! The match is a case-insensitive **whole word**, as `\b` reads one: a name joined to
//! a hyphen or a dot counts, one inside a longer identifier does not
//! ([`a_name_inside_an_identifier_is_not_a_word`] pins that limit).

use std::path::Path;
use std::process::Command;

/// The repository root, reached from this crate the way the `llms.txt` contract
/// reaches it.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

// Each name is built from two halves: this file is walked like every other and exempts
// nothing of its own, so it must not spell what it forbids. The four trackers first —
// `names()[3]` is the hosting word — then the dashboard companion's install leaf.
const NAME_HALVES: [[&str; 2]; 5] = [
    ["tre", "llo"],
    ["gi", "tea"],
    ["git", "lab"],
    ["git", "hub"],
    ["web-", "top"],
];

/// Path prefixes the walk skips.
const EXEMPT_PREFIXES: &[&str] = &[
    "docs/",    // the manuals and ADRs, which may show how to set a moved plugin up
    ".github/", // the CI workflows, whose context syntax spells the hosting word
];

/// Whole paths the walk skips, matched exactly — so only the **root** `README.md` is
/// exempt, never a crate's.
const EXEMPT_FILES: &[&str] = &[
    "llms.txt",                 // the machine-readable manual the site serves
    "README.md",                // the front page, which links the plugins and the repo
];

/// Where afkd is **hosted**, not a tracker it names: blanked out of a line before it is
/// scanned, which is also why this list may spell the word. Lower-cased at the match,
/// so the case here is only for the reader; adding a form is a visible diff.
const HOST_FORMS: &[&str] = &[
    "github.com",
    "githubusercontent.com",
    ".github/",
    "GitHub Actions",
];

/// The five names, joined from their [`NAME_HALVES`].
fn names() -> [String; 5] {
    NAME_HALVES.map(|halves| halves.concat())
}

/// Whether `path` (repo-relative, `/`-separated) is outside the contract.
fn exempt(path: &str) -> bool {
    EXEMPT_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix))
        || EXEMPT_FILES.contains(&path)
}

/// Whether `byte` would continue a word as `\b` reads one.
fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Every line of `text` naming a moved plugin as a whole word, with its 1-based number
/// and its trimmed text. ASCII lower-casing keeps every byte offset, so the host forms
/// can be blanked in place and a boundary read off the neighbouring bytes.
fn mentions(text: &str) -> Vec<(usize, String)> {
    let names = names();
    text.lines()
        .enumerate()
        .filter(|(_, line)| {
            let mut scanned = line.to_ascii_lowercase();
            for form in HOST_FORMS {
                let form = form.to_ascii_lowercase();
                scanned = scanned.replace(&form, &" ".repeat(form.len()));
            }
            let bytes = scanned.as_bytes();
            names.iter().any(|name| {
                scanned.match_indices(name.as_str()).any(|(at, _)| {
                    let before = at.checked_sub(1).map(|i| bytes[i]);
                    let after = bytes.get(at + name.len()).copied();
                    !before.is_some_and(is_word_byte) && !after.is_some_and(is_word_byte)
                })
            })
        })
        .map(|(i, line)| (i + 1, line.trim().to_owned()))
        .collect()
}

#[test]
fn no_moved_plugin_name_outside_docs_and_site() {
    let root = Path::new(REPO_ROOT);
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {} — the gate needs a git checkout: {}",
        root.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let files: Vec<&str> = listing.split('\0').filter(|p| !p.is_empty()).collect();
    assert!(
        files.contains(&"crates/engine/src/lib.rs"),
        "`git ls-files` listed {} paths but not crates/engine/src/lib.rs — the walk is not \
         reaching the tree",
        files.len()
    );

    let mut hits = Vec::new();
    let mut scanned = 0usize;
    for path in files.iter().filter(|path| !exempt(path)) {
        let text = match std::fs::read_to_string(root.join(path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            // A binary (an image, a font): no prose to name anything in.
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        scanned += 1;
        for (line, found) in mentions(&text) {
            hits.push(format!("{path}:{line}: {found}"));
        }
    }
    assert!(
        scanned > 100,
        "only {scanned} files scanned — the gate is not reaching the tree"
    );
    assert!(
        hits.is_empty(),
        "names of plugins afkd no longer ships, outside docs/ (they live in \
         afkd-plugins; the core names none of them):\n{}\n\nReword each one neutral. If \
         it is where afkd is hosted, extend HOST_FORMS in \
         crates/cli/tests/no_moved_plugin_names.rs instead.",
        hits.join("\n")
    );
}

#[test]
fn every_name_is_found_in_any_case_at_its_line() {
    for name in names() {
        let title = name[..1].to_ascii_uppercase() + &name[1..];
        let upper = name.to_ascii_uppercase();
        let text = format!(
            "first line, clean\n// a {name} board\n\n  let kind = \"{title}\";\nSET {upper} \
             · 日本語\n"
        );
        assert_eq!(
            mentions(&text),
            vec![
                (2, format!("// a {name} board")),
                (4, format!("let kind = \"{title}\";")),
                (5, format!("SET {upper} · 日本語")),
            ],
            "{name}"
        );
    }
    assert_eq!(mentions(""), [] as [(usize, String); 0]);
    assert_eq!(mentions("no tracker here\n\n"), [] as [(usize, String); 0]);
}

#[test]
fn a_hosting_form_is_not_a_mention_but_a_bare_word_beside_it_is() {
    let host = names()[3].clone();
    let line = "see https://github.com/afkd-sh/afkd, raw.githubusercontent.com, \
                .github/workflows/ci.yml and GitHub Actions";
    assert!(mentions(line).is_empty(), "{line}");
    assert_eq!(
        mentions(&line.to_ascii_uppercase()),
        [] as [(usize, String); 0]
    );
    let with_word = format!("{line}, or {host} itself");
    assert_eq!(mentions(&with_word), vec![(1, with_word.clone())]);
}

#[test]
fn a_name_inside_an_identifier_is_not_a_word() {
    for name in names() {
        let title = name[..1].to_ascii_uppercase() + &name[1..];
        let upper = name.to_ascii_uppercase();
        // Joined by a hyphen or a dot, or alone in a path segment, it is a word (`.io`,
        // since one name's `.com` is a hosting form).
        for hit in [
            format!("afkd-{name}"),
            format!("{name}.io"),
            format!("skills/{name}/SKILL.md"),
        ] {
            assert_eq!(mentions(&hit).len(), 1, "{hit}");
        }
        // Inside a longer identifier it is not — the limit of a whole-word match.
        for miss in [
            format!("{title}Client"),
            format!("MY_{upper}_TOKEN"),
            format!("{name}2"),
        ] {
            assert!(mentions(&miss).is_empty(), "{miss}");
        }
    }
}

#[test]
fn the_install_form_of_every_name_is_a_mention() {
    // How an operator installs a plugin, and how a fixture would name one: the scope
    // prefix ends in `/`, so the name after it is a whole word, for the hyphenated one too.
    for name in names() {
        for hit in [
            format!("afkd install @afkd/{name}"),
            format!("  \"@afkd/{name}\" = {{ version = \"1\" }}"),
            format!("plugins/@afkd/{name}/afkd-plugin.toml"),
        ] {
            assert_eq!(mentions(&hit), vec![(1, hit.trim().to_owned())], "{hit}");
        }
    }
}

#[test]
fn only_the_docs_the_ci_and_the_scanner_are_exempt() {
    for path in [
        "docs/x.md",
        "llms.txt",
        "README.md",
        ".github/workflows/ci.yml",
    ] {
        assert!(exempt(path), "{path}");
    }
    for path in [
        "crates/tui/README.md",
        "web/y",
        "crates/cli/tests/no_moved_plugin_names.rs",
        "examples/docs/x.conf",
    ] {
        assert!(!exempt(path), "{path}");
    }
}
