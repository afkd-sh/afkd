//! The extension contract: **every file of the afk language ends in `.afk`, and no text names
//! one by the extension it had before** (reference §1.1, lang-v2 decision 232).
//!
//! The language's files carry its own name, not the daemon's, and a stray spelling of the
//! retired extension is a file the loader never reads or a doc that tells a reader to write
//! one. So the gate reads every file `git ls-files -z` lists:
//!
//! - no path ends in the retired extension ([`OLD`]);
//! - no text holds it where it ends a file name or names the extension ([`hits`]): after a
//!   stem (`daemon`, `日本`), after a `*` (`**/*`), or bare (a `` ` `` before it), and not followed
//!   by a name character or a `-`, or by a `.` and a letter. A `/` after it ends a file name too
//!   when a stem is before it: a directory named like a file (`drafts.afk/`).
//!
//! What is not a hit, and why:
//!
//! - **afkd's directories and marker files.** The project's runtime dir and its scratch sugar
//!   (ADR-0019) and the retired home dotfolder (ADR-0075) are spelled with the daemon's name, as
//!   `.afkd-installed-for` and `.afkd-worktrees` are. A spelling right after a `/` or a `~` has no
//!   stem, so it is a directory, and so is a bare one before a `/`; one followed by `-` is a marker
//!   file. The bare directory mentions that neither shape catches are listed with their file in
//!   [`DIRECTORY_MENTIONS`], and a pair that no longer matches fails the gate.
//! - **A domain or a key path** (`app.afkd.sh`, `mcp_servers.afkd.command`, the binary's install
//!   temp `.afkd.new`): a `.` and a letter follow.
//! - **A field read off a value** (`self.afkd(…)`, `args.afkd`, `req.afkd`): the daemon's
//!   binary in a test helper or a self-update request, as [`FIELDS`] lists them.
//!
//! This file spells the retired extension to forbid it, so it is outside its own walk.

use std::path::Path;
use std::process::Command;

/// The repository root, reached from this crate the way the `llms.txt` contract reaches it.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The extension the language's files had before they took the language's own name.
const OLD: &str = ".afkd";

/// This file, which names [`OLD`] to forbid it.
const THIS_FILE: &str = "crates/cli/tests/afk_extension.rs";

/// A field named for the daemon, read off a value, and what follows it: `self.afkd(…)` and
/// `unit.afkd(…)` run the binary in the e2e helpers, `args.afkd` names it in
/// `tools/first-try`, and `req.afkd` and `install.afkd` are the `afkd` path of a self-update
/// request and of its test install. The same word before a `:`, a `"` or the end is a file or
/// a scope.
const FIELDS: &[(&str, &[char])] = &[
    ("self", &['(', ')']),
    ("unit", &['(']),
    ("args", &[' ', ')', '}']),
    ("req", &[' ', ')', ']', '`', '\n']),
    ("install", &[')', ',', ']']),
];

/// Each bare mention of afkd's own directories that neither a `/`, a `~` nor a following `/` or
/// `-` marks as one, as `(path, fragment of its line)`.
const DIRECTORY_MENTIONS: &[(&str, &str)] = &[
    ("crates/app/src/lib.rs", r#"join(".afkd")"#),
    ("crates/app/src/lib.rs", r#"!message.contains(".afkd")"#),
    (
        "crates/app/src/selfuninstall.rs",
        r#"[".afkd", "worktrees"]"#,
    ),
    ("crates/app/src/selfuninstall.rs", "`.afkd` director"),
    ("crates/app/src/selfuninstall.rs", r#"join(".afkd")"#),
    ("crates/cli/tests/cli.rs", r#"join(".afkd")"#),
    ("crates/cli/tests/cli.rs", r#"[".afkd", ".config""#),
    (
        "crates/cli/tests/config_manuals.rs",
        "home-anchored `.afkd`",
    ),
    (
        "crates/cli/tests/config_manuals.rs",
        "a `.afkd` literal **home-anchored**",
    ),
    (
        "crates/cli/tests/config_manuals.rs",
        r#"match_indices(".afkd")"#,
    ),
    ("crates/cli/tests/e2e_headless.rs", r#"join(".afkd")"#),
    ("crates/cli/tests/e2e_self_uninstall.rs", r#"join(".afkd")"#),
    (
        "crates/engine/src/context.rs",
        "`.afkd` is afkd's runtime dir",
    ),
    ("crates/wire/src/paths.rs", "`.afkd` namespace"),
    (
        "docs/adr/0019-afkd-runtime-namespace.md",
        "`.afkd` scratch sugar",
    ),
    (
        "docs/adr/0019-afkd-runtime-namespace.md",
        "`.afkd` had grown",
    ),
    (
        "docs/adr/0019-afkd-runtime-namespace.md",
        r#"SCRATCH_SUGAR = ".afkd""#,
    ),
    (
        "docs/adr/0019-afkd-runtime-namespace.md",
        "`.afkd` namespace",
    ),
    (
        "docs/adr/0019-afkd-runtime-namespace.md",
        "`.afkd`, not under it",
    ),
    (
        "docs/adr/0033-command-steps-as-fallible-operations.md",
        "(.afkd exists",
    ),
    (
        "docs/adr/0075-xdg-base-directories.md",
        "`.afkd` leaf onto it",
    ),
    (
        "docs/adr/0075-xdg-base-directories.md",
        "home-anchored `.afkd`",
    ),
    ("docs/architecture-review.md", "`.afkd` namespaces"),
    ("docs/cli.md", "keeps\nits `.afkd`"),
];

/// Every path `git ls-files -z` lists at the repository root.
fn tracked() -> Vec<String> {
    let root = Path::new(REPO_ROOT);
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {}: the gate needs a git checkout: {}",
        root.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let files: Vec<String> = listing
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    assert!(
        files.iter().any(|path| path == "crates/lang/src/loader.rs"),
        "`git ls-files` listed {} paths but not crates/lang/src/loader.rs: the walk is not \
         reaching the tree",
        files.len()
    );
    files
}

/// Whether `c` continues a name, so an [`OLD`] before it is not where a file name ends.
fn continues_a_name(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The byte offsets in `text` where [`OLD`] ends a file name or names the extension.
fn hits(text: &str) -> Vec<usize> {
    text.match_indices(OLD)
        .map(|(at, _)| at)
        .filter(|&at| {
            let before = &text[..at];
            let mut after = text[at + OLD.len()..].chars();
            let next = after.next();
            let ends_here = match next {
                // A stem before it makes it the extension on a directory (`drafts.afk/`); a bare
                // one is afkd's runtime dir (`.afkd/worktrees`).
                Some('/') => before.chars().next_back().is_some_and(continues_a_name),
                Some(c) if continues_a_name(c) || c == '-' => false,
                Some('.') => !after.next().is_some_and(|c| c.is_ascii_alphabetic()),
                _ => true,
            };
            let under_a_directory = before.ends_with('/') || before.ends_with('~');
            let a_field = FIELDS.iter().any(|(owner, then)| {
                before.ends_with(owner)
                    && !before[..before.len() - owner.len()]
                        .chars()
                        .next_back()
                        .is_some_and(continues_a_name)
                    && next.is_some_and(|c| then.contains(&c))
            });
            ends_here && !under_a_directory && !a_field
        })
        .collect()
}

/// The line of `text` that holds byte offset `at`, and its 1-based number.
fn line_at(text: &str, at: usize) -> (usize, &str) {
    let start = text[..at].rfind('\n').map_or(0, |n| n + 1);
    let end = text[at..].find('\n').map_or(text.len(), |n| at + n);
    (text[..at].matches('\n').count() + 1, &text[start..end])
}

/// Whether the hit at `at` in `path`'s `text` is one of [`DIRECTORY_MENTIONS`]: its fragment
/// covers the hit, on the hit's line or across the line break the fragment names.
fn a_directory_mention(path: &str, text: &str, at: usize) -> Option<usize> {
    DIRECTORY_MENTIONS.iter().position(|&(listed, fragment)| {
        listed == path
            && text
                .match_indices(fragment)
                .any(|(start, _)| start <= at && at < start + fragment.len())
    })
}

#[test]
fn no_tracked_path_ends_in_the_old_extension() {
    let old: Vec<String> = tracked()
        .into_iter()
        .filter(|path| path.ends_with(OLD))
        .collect();
    assert!(
        old.is_empty(),
        "{} tracked files still end in {OLD}; a file of the afk language ends in .afk:\n{}",
        old.len(),
        old.join("\n")
    );
}

#[test]
fn no_tracked_text_names_a_file_by_the_old_extension() {
    let root = Path::new(REPO_ROOT);
    let mut found = Vec::new();
    let mut used = vec![false; DIRECTORY_MENTIONS.len()];
    for path in tracked().iter().filter(|path| *path != THIS_FILE) {
        let text = match std::fs::read_to_string(root.join(path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            // A binary (an image, a font): no text to name a file in.
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        for at in hits(&text) {
            if let Some(listed) = a_directory_mention(path, &text, at) {
                used[listed] = true;
            } else {
                let (number, line) = line_at(&text, at);
                found.push(format!("{path}:{number}: {}", line.trim()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "{} lines name a file by {OLD}; the afk language's files end in .afk:\n{}",
        found.len(),
        found.join("\n")
    );
    let stale: Vec<String> = DIRECTORY_MENTIONS
        .iter()
        .zip(&used)
        .filter(|(_, used)| !**used)
        .map(|((path, fragment), _)| format!("{path}: {fragment}"))
        .collect();
    assert!(
        stale.is_empty(),
        "these directory mentions match no line any more; drop them from DIRECTORY_MENTIONS:\n{}",
        stale.join("\n")
    );
}

#[test]
fn a_file_name_a_glob_and_the_bare_extension_are_hits() {
    for text in [
        "~/.config/afkd/daemon.afkd",
        "clients/acme/請求.afkd:3:1",
        r#"match "**/*.afkd""#,
        "every `.afkd` file",
        "ends in .afkd.",
        r#"ends_with(".afkd")"#,
        "messy.afkd\\n",
        "the first is here (apps/args.afkd:9)",
        "\"variable.language.self.afkd\"",
        "plugins/@local/notes/drafts.afkd/services.afk",
    ] {
        assert_eq!(hits(text).len(), 1, "{text}");
    }
}

#[test]
fn a_directory_a_marker_a_domain_and_a_field_are_not_hits() {
    // The home dotfolder is built here, since the dotfolder sweep refuses it spelled whole
    // outside the historical record.
    let home_dotfolder = format!("~/{OLD}/runs");
    for text in [
        home_dotfolder.as_str(),
        "<work_dir>/.afkd/skills",
        "develop/.work/.afkd",
        ".afkd/worktrees",
        "plugins/@acme/x/.afkd-installed-for",
        "https://app.afkd.sh/mcp",
        "mcp_servers.afkd.command",
        "dest_dir.join(\".afkd.new\")",
        "self.afkd(&[\"status\"])",
        "unit.afkd(&[\"run\", service])",
        "{args.afkd}",
        "built = args.afkd is None",
        "for exe in [&req.afk, &req.afkd] {",
        "installed_sum(&req.afkd)?",
        "std::fs::read(&install.afkd).unwrap()",
    ] {
        assert!(hits(text).is_empty(), "{text}: {:?}", hits(text));
    }
}
