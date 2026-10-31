//! The dead-code-allow contract: **every `#[allow(dead_code)]` in the workspace
//! carries a comment that says why the item is unread.**
//!
//! This codebase deliberately keeps some currently-unread code — a compile-time
//! exhaustiveness guard, a field written but never read back, a `tests/common`
//! module compiled into binaries that use only half of it. Each of those is a
//! *decision*, and a decision nobody wrote down is indistinguishable from an
//! oversight the next reader has to re-derive with greps.
//!
//! The property is enforced here rather than asserted once in a commit message,
//! because a commit-message claim rots the moment the next slice lands an allow.
//! It follows the repo-walking precedent in [`config_manuals`](../config_manuals.rs)
//! (reach the repo root through `CARGO_MANIFEST_DIR`) and the colocated drift guards
//! in `crates/tui/src/legend.rs`.
//!
//! **What it can and cannot check.** Nothing can machine-check that a comment is
//! *true*; what is enforceable is that the allow has a comment **of its own** — a
//! plain `//` line adjacent to the attribute, not the item's `///`/`//!` doc, which
//! describes the item and would let every documented item pass vacuously. So the
//! guard demands a line comment immediately above the attribute (blank lines
//! skipped) or trailing it, and deliberately keeps **no** exception list: the sites
//! present today all satisfy it, so the list starts — and should stay — empty.
//!
//! One shape to know when adding a site: the justification must be the **last**
//! non-blank line before the attribute. Stacking another attribute (or a `///` doc)
//! between the comment and the allow reads as unjustified — write the justification
//! immediately above the attribute stack's allow, or trail it on the same line.

#![allow(
    clippy::assert_is_empty,
    clippy::single_char_pattern,
    reason = "cleared by the next change"
)]

use std::path::{Path, PathBuf};

/// The crate root of the workspace, reached from this crate the way the `llms.txt`
/// contract reaches the repo root.
const CRATES_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");

/// This file, whose fixture strings quote attribute lines verbatim and would
/// otherwise be scanned as real sites. It is the one file the walk skips; its own
/// examples are checked by [`the_scan_reads_adversarial_sources`] instead.
const SELF_FILE: &str = "dead_code_allows.rs";

/// An unjustified `#[allow(dead_code)]`: its 1-based line number and the line itself.
#[derive(Debug, PartialEq, Eq)]
struct Unjustified {
    line: usize,
    text: String,
}

/// Whether `line` is an attribute (inner or outer) that silences `dead_code` — `allow`
/// or its lint-must-fire sibling `expect`, which is just as much a decision to write
/// down. Matched in **attribute position** — the trimmed line must start with the
/// attribute opener — so a quoted occurrence inside a string literal is not a site.
fn is_dead_code_allow(line: &str) -> bool {
    const OPENERS: [&str; 4] = ["#[allow(", "#![allow(", "#[expect(", "#![expect("];
    let trimmed = line.trim_start();
    OPENERS.iter().any(|o| trimmed.starts_with(o)) && trimmed.contains("dead_code")
}

/// Whether `line` is a **plain** line comment — the kind that justifies the allow.
/// A `///` or `//!` doc comment documents the *item*, so it does not count: every
/// documented item would pass without anyone ever writing down why it is unread.
fn is_justification(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("//") && !trimmed.starts_with("///") && !trimmed.starts_with("//!")
}

/// Every `dead_code` allow in `source` that has no adjacent justification: no
/// trailing `//` on the attribute line, and no plain line comment as the nearest
/// preceding non-blank line.
fn unjustified_allows(source: &str) -> Vec<Unjustified> {
    let lines: Vec<&str> = source.lines().collect();
    lines
        .iter()
        .enumerate()
        .filter(|(_, line)| is_dead_code_allow(line))
        .filter(|(i, line)| {
            let trailing = line.split_once("]").is_some_and(|(_, rest)| {
                let rest = rest.trim_start();
                rest.starts_with("//")
            });
            let preceded = lines[..*i]
                .iter()
                .rev()
                .find(|prev| !prev.trim().is_empty())
                .is_some_and(|prev| is_justification(prev));
            !(trailing || preceded)
        })
        .map(|(i, line)| Unjustified {
            line: i + 1,
            text: line.trim().to_owned(),
        })
        .collect()
}

/// Every `.rs` file under `dir`, recursively, sorted — minus this file.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path());
    for path in entries {
        if path.is_dir() {
            files.extend(rust_files(&path));
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs")
            && path.file_name().and_then(|n| n.to_str()) != Some(SELF_FILE)
        {
            files.push(path);
        }
    }
    files.sort();
    files
}

#[test]
fn every_dead_code_allow_is_justified() {
    let files = rust_files(Path::new(CRATES_ROOT));
    assert!(
        files.len() > 50,
        "the walk found only {} source files — it is not reaching the crates",
        files.len()
    );

    let mut offenders = Vec::new();
    let mut sites = 0usize;
    for path in &files {
        let source = std::fs::read_to_string(path).expect("source is readable");
        sites += source.lines().filter(|l| is_dead_code_allow(l)).count();
        for found in unjustified_allows(&source) {
            offenders.push(format!("{}:{}: {}", path.display(), found.line, found.text));
        }
    }

    assert!(
        sites > 0,
        "no `dead_code` allow found at all — the scan is broken, not the tree"
    );
    assert!(
        offenders.is_empty(),
        "every `#[allow(dead_code)]` needs an adjacent `//` comment saying why the item is \
         unread (an item's own `///`/`//!` doc does not count — it describes the item, not \
         the allow). Unjustified:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn the_scan_reads_adversarial_sources() {
    // Every shape the tree actually contains, plus the ones that would fool a naive
    // "is there a comment above it" check: a blanket inner attribute under a module
    // doc, a combined allow list, indentation, unicode/long justifications, a blank
    // line between the comment and the attribute, a doc-comment-only site, an
    // allow that is not about dead code, an `expect` in both shapes, quoted decoys,
    // and an attribute on line 1.
    let source = r##"//! A module doc — describes the module, so it must NOT justify the allow below.
// The blanket allow is per-file: this module is compiled into every integration-test
// binary in the crate, so a helper only some of them use reads as dead in the others.
#![allow(dead_code)]

/// A helper whose doc explains what it does and nothing about why it is unread.
#[allow(dead_code)]
fn undocumented_allow() {}

/// A guard.
// Allowed because it is a compile-time check — “never called” is the point (très bien).
    #[allow(dead_code, unused_imports)]
fn combined_and_indented() {}

// A justification may be separated from its attribute by blank lines.

#[allow(unused_imports, dead_code)]
fn justification_across_a_blank_line() {}

#[allow(deprecated)]
fn not_a_dead_code_allow() {}

/// An `expect` silences the lint just as an `allow` does, and its doc justifies neither.
#[expect(dead_code)]
fn undocumented_expect() {}

// Allowed only until the reader lands, so `expect` fires the day it does.
#[expect(dead_code)]
fn justified_expect() {}

#[allow(dead_code)] // trailing justification: the write side is live, the read side is gone
fn trailing_comment() {}

fn decoys() {
    let quoted = "#[allow(dead_code)]";
    let listed = vec![
        "#[allow(dead_code)]",
    ];
}
"##;

    assert_eq!(
        unjustified_allows(source),
        vec![
            Unjustified {
                line: 7,
                text: "#[allow(dead_code)]".to_owned(),
            },
            Unjustified {
                line: 24,
                text: "#[expect(dead_code)]".to_owned(),
            },
        ],
        "only the doc-comment-only sites are unjustified"
    );

    // The site count proves the decoys and the `deprecated` allow are not counted as
    // sites at all (seven real sites: blanket, doc-only, combined, across-blank, trailing,
    // and the two `expect`s).
    assert_eq!(source.lines().filter(|l| is_dead_code_allow(l)).count(), 7);

    // An attribute on the very first line has no preceding line and must not panic.
    assert_eq!(
        unjustified_allows("#![allow(dead_code)]\n"),
        vec![Unjustified {
            line: 1,
            text: "#![allow(dead_code)]".to_owned(),
        }]
    );

    // An empty source, and one with no allow at all, are silent.
    assert!(unjustified_allows("").is_empty());
    assert!(unjustified_allows("fn main() {}\n").is_empty());
}
