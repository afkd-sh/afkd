//! The skill-tier contract: **outside the historical record, nothing in the afkd repository
//! names a bundled skill.**
//!
//! afkd once compiled a skill set into its binary, a fourth and lowest search tier that
//! `afkd unpack-skills` could copy out, and its last member, `skills/telegram`, moved into
//! the `@afkd/telegram` plugin. A skill now resolves through the project's `.afkd/skills`,
//! the config directory's `skills/` and the installed plugins, and nothing else, so no code,
//! test, fixture, tool or page may describe the tier again.
//!
//! The walk covers every file `git ls-files` lists, and every untracked one it does not
//! ignore, so a new file is in scope before it is added. What is exempt is the record
//! ([`EXEMPT_PREFIXES`], [`EXEMPT_FILES`]) and the one argv row that proves the removed
//! command's word is a plain PATH now ([`ALLOWED_LINES`]).
//!
//! The match is a case-insensitive **substring** ([`NEEDLES`]): each needle is specific
//! enough that it names the tier wherever it appears, in prose, an identifier or a path,
//! while "bundled" in its other senses (a bundled helper, a JS bundle) passes.

use std::path::Path;
use std::process::Command;

/// The repository root, reached from this crate the way the `llms.txt` contract
/// reaches it.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// What names the tier, lower-case here; the match ignores ASCII case.
const NEEDLES: &[&str] = &[
    "bundled skill",   // the tier in prose, and its plural
    "bundled_skill",   // a snake-case identifier (`bundled_skills()`)
    "bundled-skill",   // a kebab-case word (the ADR's file name, a lint rule)
    "bundledskill",    // a camel-case type (`BundledSkills`)
    "skills bundled",  // the tier table's old fourth row
    "skills/telegram", // afkd's own skill directory
    "unpack-skills",   // the command that copied the tier out
    "unpack_skills",   // its snake-case identifiers
    "unpackskills",    // its camel-case route
];

/// Path prefixes the walk skips: the record, which says what was true when it was written.
const EXEMPT_PREFIXES: &[&str] = &[
    "docs/adr/",     // the decisions, ADR-0062 the tier's own, each with its status
    "docs/archive/", // retired notes, kept as they were
];

/// Whole paths the walk skips, matched exactly.
const EXEMPT_FILES: &[&str] = &[
    "docs/architecture-review.md", // a dated review of the tree as it stood
    "docs/coverage-baseline.md",   // a ledger of past pickups, true as of each entry
    "crates/cli/tests/no_bundled_skills.rs", // this file, whose needles spell the tier
];

/// Lines that may hold a needle, each as its path and its whole trimmed text.
const ALLOWED_LINES: &[(&str, &str)] = &[
    // The removed command's word routes as a PATH, like any other non-command.
    (
        "crates/cli/src/args.rs",
        r#"(&["unpack-skills"], run(Some("unpack-skills"))),"#,
    ),
    // The test program's root declares this file as a module of it.
    ("crates/cli/tests/main.rs", "mod no_bundled_skills;"),
    // The afkd-verb gate walks the same file list through this file's `listed`.
    (
        "crates/cli/tests/no_afkd_verbs.rs",
        "use crate::no_bundled_skills::listed;",
    ),
];

/// Whether `path` (repo-relative, `/`-separated) is outside the contract.
fn exempt(path: &str) -> bool {
    EXEMPT_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix))
        || EXEMPT_FILES.contains(&path)
}

/// Every line of `text` holding a needle, with its 1-based number and its trimmed text.
fn mentions(text: &str) -> Vec<(usize, String)> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| {
            let scanned = line.to_ascii_lowercase();
            NEEDLES.iter().any(|needle| scanned.contains(needle))
        })
        .map(|(i, line)| (i + 1, line.trim().to_owned()))
        .collect()
}

/// The paths `git ls-files` lists with `args`, run at the repository root.
pub(crate) fn listed(root: &Path, args: &[&str]) -> Vec<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git {args:?}` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git {args:?}` failed in {} — the gate needs a git checkout: {}",
        root.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    listing
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect()
}

#[test]
fn no_bundled_skill_is_named_outside_the_record() {
    let root = Path::new(REPO_ROOT);
    let mut files = listed(root, &["ls-files", "-z"]);
    files.extend(listed(
        root,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    ));
    assert!(
        files
            .iter()
            .any(|path| path == "crates/engine/src/skills.rs"),
        "`git ls-files` listed {} paths but not crates/engine/src/skills.rs — the walk is not \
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
            if !ALLOWED_LINES.contains(&(path.as_str(), found.as_str())) {
                hits.push(format!("{path}:{line}: {found}"));
            }
        }
    }
    assert!(
        scanned > 100,
        "only {scanned} files scanned — the gate is not reaching the tree"
    );
    assert!(
        hits.is_empty(),
        "afkd bundles no skill, but these lines name the tier (a skill resolves through the \
         project, the config directory's skills/ and the installed plugins):\n{}\n\nReword \
         each one. If it is part of the record, extend EXEMPT_FILES in \
         crates/cli/tests/no_bundled_skills.rs instead.",
        hits.join("\n")
    );
}

#[test]
fn every_needle_is_found_in_any_case() {
    for needle in NEEDLES {
        let title = needle[..1].to_ascii_uppercase() + &needle[1..];
        let upper = needle.to_ascii_uppercase();
        let text = format!(
            "first line, clean\n// the {needle} tier\n\n  let kind = \"{title}\";\nSET {upper} \
             · 日本語\na bundled helper and a bundled module\n"
        );
        assert_eq!(
            mentions(&text),
            vec![
                (2, format!("// the {needle} tier")),
                (4, format!("let kind = \"{title}\";")),
                (5, format!("SET {upper} · 日本語")),
            ],
            "{needle}"
        );
    }
    assert_eq!(mentions(""), [] as [(usize, String); 0]);
    assert_eq!(
        mentions("a skill from @afkd/telegram\nskills: [python3]\n"),
        [] as [(usize, String); 0]
    );
}

#[test]
fn only_the_record_and_this_file_are_exempt() {
    for path in [
        "docs/adr/0062-two-tier-bundled-skills.md",
        "docs/archive/x.md",
        "docs/architecture-review.md",
        "docs/coverage-baseline.md",
        "crates/cli/tests/no_bundled_skills.rs",
    ] {
        assert!(exempt(path), "{path}");
    }
    for path in [
        "docs/configuration.md",
        "docs/test-coverage-matrix.md",
        "docs/coverage-baseline.mdx",
        "llms.txt",
        "README.md",
        "crates/cli/src/args.rs",
        "skills/telegram/SKILL.md",
    ] {
        assert!(!exempt(path), "{path}");
    }
}
