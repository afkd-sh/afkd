//! The command-name contract: **every command the text prints reads `afk <verb>`, never
//! `afkd <verb>`.**
//!
//! `afk` takes every command a person types and `afkd` is the daemon alone, so a message that
//! tells a reader to run `afkd stop web` or `afkd @orion status` sends them to a refusal. This
//! gate fails on `afkd` followed by one of afk's command words ([`COMMAND_WORDS`]), by `@` and a
//! target, or by a placeholder for a command word ([`PLACEHOLDERS`]: `afkd <verb>`), and reads:
//!
//! - every **string literal** outside test code under `crates/*/src`, as `no_retired_words`
//!   reads them;
//! - every **`.afk` asset** the app ships under `crates/app/assets`, comments included;
//! - both binaries' **help screens and refusal hints**;
//! - **every file** `git ls-files` lists, and every untracked one it does not ignore, so a new
//!   file is in scope before it is added: the pages, the Rust code with its comments, the tests
//!   and their fixtures, the manifests, the tools and the notes for agents. `#!/usr/bin/env
//!   afkd` is refused on any line, since that shebang starts the daemon instead of running the
//!   script.
//!
//! Only the record and a verbatim copy of a third-party release, the `@afkd/telegram` manifest,
//! are out of scope ([`EXEMPT_PREFIXES`], [`EXEMPT_FILES`]): the record says what was true when
//! it was written, and the copy's wording is not afkd's to change. Besides them,
//! [`ALLOWED_LINES`] admits the few lines that spell the refused form to prove the refusal.
//!
//! The match is a whole-word one ([`afkd_commands`]), so prose that names the product passes:
//! `afkd starts`, `afkd.set_capacity`, `@afkd/telegram`, `afkd daemon.afk` and `afkd 1.2.3`.
//! A sentence whose subject is afkd and whose verb is also a command word (`afkd runs its own
//! files`) is reworded, and so is a noun before a command word ("an afkd run").

use std::collections::BTreeSet;
use std::path::Path;

use crate::common::*;
use crate::no_bundled_skills::listed;
use crate::no_retired_words::{rust_text, sources};

/// Path prefixes the file walk skips: the record, which says what was true when it was written.
const EXEMPT_PREFIXES: &[&str] = &[
    "docs/adr/",     // the decisions, each with its status
    "docs/archive/", // retired notes, kept as they were
];

/// Whole paths the file walk skips, matched exactly.
const EXEMPT_FILES: &[&str] = &[
    // The dated ledgers, each carrying a "Living ledger … not necessarily at HEAD" or a
    // "History" banner.
    "docs/architecture-review.md",
    "docs/code-quality-review.md",
    "docs/coverage-baseline.md",
    "docs/doc-coverage.md",
    "docs/lang-v2.md",
    "docs/language-design-review.md",
    "docs/rust-conventions-review.md",
    "docs/security-review.md",
    "docs/test-coverage-matrix.md",
    // The extension's changelog, a history of what each version said.
    "tools/vscode-afkd/CHANGELOG.md",
    // A verbatim copy of the released `@afkd/telegram` manifest, a third-party release whose
    // wording is not afkd's to change: its comment "The slots afkd runs" reads as the command.
    "crates/lang/src/fence/telegram.toml",
    // This file, whose fixtures spell the refused form.
    "crates/cli/tests/no_afkd_verbs.rs",
];

/// Lines that may name an `afkd` command, each as its path and its whole trimmed text: the ones
/// that prove the refusal.
const ALLOWED_LINES: &[(&str, &str)] = &[
    (
        "crates/cli/src/daemon_args.rs",
        "/// their own: `afkd stop web` is refused as `stop`, whose hint is `afk stop`.",
    ),
    (
        "crates/cli/src/render.rs",
        r#"assert!(!text.contains("afkd validate"), "{text}");"#,
    ),
    (
        "crates/cli/tests/e2e_two_binaries.rs",
        r#"/// Whether `text` holds `spelling` as a whole word, so `afkd start` is not found in "afkd starts"."#,
    ),
    (
        "crates/cli/tests/e2e_two_binaries.rs",
        r#"for spelling in [format!("afk {word}"), format!("afkd {word}")] {"#,
    ),
];

/// The words `afk --help` lists as commands, checked both ways against its `COMMANDS` rows by
/// [`the_command_words_are_the_commands_afk_prints`], so a new verb fails the gate until it is
/// listed here.
const COMMAND_WORDS: &[&str] = &[
    "validate",
    "doctor",
    "lint",
    "test",
    "doc",
    "status",
    "top",
    "plugins",
    "install",
    "update",
    "uninstall",
    "trace",
    "start",
    "stop",
    "restart",
    "run",
    "reload",
    "runs",
    "queue",
    "fmt",
    "cloud",
    "self-uninstall",
    "self-update",
];

/// The placeholders that stand where a command word goes, so `afkd <verb>` and `afkd {word}` are
/// as wrong as `afkd stop`. The daemon's own forms (`afkd [PATH]`, `afkd {version}`) are not
/// listed.
const PLACEHOLDERS: &[&str] = &[
    "<verb>",
    "<invocation>",
    "<args>",
    "{verb}",
    "{word}",
    "{args",
    "[options]",
];

/// Whether `byte` would continue a word as `\b` reads one.
fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Each `afkd <command>` or `afkd @target` of `text`, as `(byte offset of afkd, the match)`.
///
/// `afkd` counts as a whole word: the byte before it is not a word character, `-`, `.` or `/`,
/// and whitespace follows it. A command word matches whole and longest first: the byte after it
/// is not a word character or `-`. `@` and a target match unless the target holds a `/`, since
/// `@scope/leaf` is a path to the CLI, not a host.
fn matches(text: &str) -> Vec<(usize, String)> {
    let mut words: Vec<&str> = COMMAND_WORDS.to_vec();
    words.sort_by_key(|word| std::cmp::Reverse(word.len()));
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    for (at, _) in text.match_indices("afkd") {
        let boundary = !at
            .checked_sub(1)
            .is_some_and(|i| is_word_byte(bytes[i]) || matches!(bytes[i], b'-' | b'.' | b'/'));
        let after = &text[at + "afkd".len()..];
        let rest = after.trim_start_matches([' ', '\t']);
        if !boundary || rest.len() == after.len() || !after.starts_with([' ', '\t']) {
            continue;
        }
        if let Some(target) = rest.strip_prefix('@') {
            let target = target.split_whitespace().next().unwrap_or("");
            if !target.is_empty() && !target.contains('/') {
                found.push((at, format!("afkd @{target}")));
            }
            continue;
        }
        if let Some(placeholder) = PLACEHOLDERS.iter().find(|p| rest.starts_with(**p)) {
            found.push((at, format!("afkd {placeholder}")));
            continue;
        }
        let word = words.iter().find(|word| {
            rest.starts_with(**word)
                && !rest
                    .as_bytes()
                    .get(word.len())
                    .is_some_and(|&b| is_word_byte(b) || b == b'-')
        });
        if let Some(word) = word {
            found.push((at, format!("afkd {word}")));
        }
    }
    found
}

/// The characters of a comment marker and the blanks around it, skipped at the head of a wrapped
/// line: `//`, `///`, `//!`, `#`, `*` and `>`.
const COMMENT_MARKS: [char; 7] = ['/', '!', '#', '*', '>', ' ', '\t'];

/// Each command `afkd` is written with in `text`: `afkd stop`, `afkd @orion`.
fn afkd_commands(text: &str) -> Vec<String> {
    matches(text).into_iter().map(|(_, found)| found).collect()
}

/// The lines of the file `path`, given as `(line, text)` pieces, that write an `afkd` command,
/// as `path:line: text`. A piece that ends in `afkd` is joined to the piece on the next line
/// before matching, so a literal continued with `\` after `afkd ` cannot hide its command; a
/// comment marker leading that next piece (`//`, `///`, `//!`, `#`, `*` or `>`) is skipped, so a
/// wrapped comment cannot hide it either.
fn offenders(path: &str, pieces: &[(usize, String)]) -> Vec<String> {
    let mut found = Vec::new();
    for (k, (line, text)) in pieces.iter().enumerate() {
        let mut hit = !afkd_commands(text).is_empty();
        let head = text.trim_end();
        if !hit && head.ends_with("afkd") {
            if let Some((_, next)) = pieces.get(k + 1).filter(|(next, _)| *next == line + 1) {
                let tail = next.trim_start_matches(COMMENT_MARKS);
                let joined = format!("{head} {tail}");
                hit = matches(&joined)
                    .iter()
                    .any(|(at, _)| *at + "afkd".len() >= head.len());
            }
        }
        if hit {
            found.push(format!("{path}:{line}: {}", text.trim()));
        }
    }
    found
}

/// The `.afk` assets the app ships, as `(repo-relative path, lines)`.
fn assets() -> Vec<(String, Vec<(usize, String)>)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../app/assets");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.expect("a directory entry").path();
        if path.extension().is_none_or(|ext| ext != "afk") {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let name = path.file_name().expect("a file name").to_string_lossy();
        let lines = text
            .lines()
            .enumerate()
            .map(|(i, line)| (i + 1, line.to_owned()))
            .collect();
        files.push((format!("crates/app/assets/{name}"), lines));
    }
    files.sort();
    files
}

#[test]
fn no_printed_command_names_afkd() {
    let mut hits = Vec::new();

    let mut by_file: Vec<(String, Vec<(usize, String)>)> = Vec::new();
    for (path, line, text) in sources().literals {
        match by_file.last_mut() {
            Some((last, pieces)) if *last == path => pieces.push((line, text)),
            _ => by_file.push((path, vec![(line, text)])),
        }
    }
    for (path, pieces) in &by_file {
        hits.extend(offenders(path, pieces));
    }

    let assets = assets();
    assert!(
        assets
            .iter()
            .any(|(path, _)| path.ends_with("/default-config.afk")),
        "the asset glob did not find default-config.afk: {:?}",
        assets.iter().map(|(path, _)| path).collect::<Vec<_>>()
    );
    for (path, lines) in &assets {
        hits.extend(offenders(path, lines));
    }

    assert!(
        hits.is_empty(),
        "text that prints an `afkd` command: afk takes every command, afkd is the daemon alone, \
         so write `afk <verb>` and `afk @host <verb>`:\n{}",
        hits.join("\n")
    );
}

/// Whether `hit`, one `path:line: text` row of [`offenders`] for `path`, is an allowed line.
fn allowed(path: &str, hit: &str) -> bool {
    let text = hit
        .strip_prefix(path)
        .and_then(|rest| rest.strip_prefix(':'))
        .and_then(|rest| rest.split_once(": "))
        .map_or("", |(_, text)| text);
    ALLOWED_LINES.contains(&(path, text))
}

/// Whether `path` (repo-relative, `/`-separated) is part of the record.
fn exempt(path: &str) -> bool {
    EXEMPT_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix))
        || EXEMPT_FILES.contains(&path)
}

#[test]
fn no_file_outside_the_record_names_an_afkd_command() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = listed(&root, &["ls-files", "-z"]);
    files.extend(listed(
        &root,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    ));

    let mut hits = Vec::new();
    let mut walked = Vec::new();
    for path in files.iter().filter(|path| !exempt(path)) {
        let bytes = match std::fs::read(root.join(path)) {
            Ok(bytes) => bytes,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        // A binary (an image, a font): no prose to name anything in.
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        walked.push(path.as_str());
        let lines: Vec<(usize, String)> = text
            .lines()
            .enumerate()
            .map(|(i, line)| (i + 1, line.to_owned()))
            .collect();
        hits.extend(
            offenders(path, &lines)
                .into_iter()
                .filter(|hit| !allowed(path, hit)),
        );
        for (line, text) in &lines {
            if text.contains("#!/usr/bin/env afkd") {
                hits.push(format!("{path}:{line}: {}", text.trim()));
            }
        }
    }

    assert!(
        walked.len() > 100,
        "only {} files walked: the gate is not reaching the tree",
        walked.len()
    );
    assert!(
        walked.contains(&"docs/cli.md")
            && walked.contains(&"llms.txt")
            && walked.iter().any(|page| {
                page.starts_with("examples/")
                    && Path::new(page)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("afk"))
            }),
        "the walk misses docs/cli.md, llms.txt or an example"
    );
    for path in EXEMPT_FILES {
        assert!(
            root.join(path).is_file(),
            "EXEMPT_FILES lists {path}, which is gone"
        );
    }
    for (path, text) in ALLOWED_LINES {
        let file = std::fs::read_to_string(root.join(path))
            .unwrap_or_else(|e| panic!("ALLOWED_LINES lists {path}: {e}"));
        assert!(
            file.lines().any(|line| line.trim() == *text),
            "ALLOWED_LINES lists a line of {path} that is gone: {text}"
        );
    }

    assert!(
        hits.is_empty(),
        "files that tell a reader to type an `afkd` command: afk takes every command, afkd is \
         the daemon alone, so write `afk <verb>`, `afk @host <verb>` and `#!/usr/bin/env afk`, \
         and reword a noun before a command word (\"an afkd run\"). A line that must spell the \
         refused form goes in ALLOWED_LINES, the record in EXEMPT_PREFIXES or EXEMPT_FILES:\n{}",
        hits.join("\n")
    );
}

/// The words the `COMMANDS` section of `help` lists: the first word of each row.
fn command_words(help: &str) -> BTreeSet<String> {
    help.split("\nCOMMANDS\n")
        .nth(1)
        .and_then(|section| section.split("\nOPTIONS\n").next())
        .expect("the help screen has a COMMANDS section")
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

/// A run's stdout and stderr, one after the other.
fn streams(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn the_command_words_are_the_commands_afk_prints() {
    let dir = dir_with_config(NEUTRAL);
    let out = run_subcommand_args(dir.path(), &["--help"]);
    assert_eq!(out.status.code(), Some(0), "{}", streams(&out));
    let printed = command_words(&String::from_utf8_lossy(&out.stdout));
    let listed: BTreeSet<String> = COMMAND_WORDS
        .iter()
        .map(|word| (*word).to_owned())
        .collect();
    assert_eq!(
        printed.difference(&listed).collect::<Vec<_>>(),
        Vec::<&String>::new(),
        "`afk --help` lists a command COMMAND_WORDS lacks: add it, so the gate sees `afkd <it>`"
    );
    assert_eq!(
        listed.difference(&printed).collect::<Vec<_>>(),
        Vec::<&String>::new(),
        "COMMAND_WORDS lists a word `afk --help` does not"
    );

    for word in COMMAND_WORDS {
        let out = run_daemon_args(dir.path(), &[word]);
        let text = streams(&out);
        assert_eq!(out.status.code(), Some(2), "`afkd {word}`: {text}");
        assert!(
            text.contains(&format!("afk {word}")),
            "`afkd {word}` refuses without the hint `afk {word}`: {text}"
        );
    }
}

#[test]
fn neither_binarys_help_or_refusals_name_an_afkd_command() {
    let dir = dir_with_config(NEUTRAL);
    std::fs::write(dir.path().join("daemon.afk"), NEUTRAL).expect("write the config");
    let mut runs: Vec<(&str, Vec<&str>)> = vec![
        ("afk", vec!["--help"]),
        ("afkd", vec!["--help"]),
        ("afkd", vec!["@orion", "status"]),
        ("afkd", vec!["--install", "x.afk"]),
        ("afkd", vec!["--key", "k"]),
        ("afkd", vec!["--check"]),
        ("afkd", vec!["-v", "s.afk"]),
        ("afk", vec!["--bogus"]),
        ("afk", vec!["daemon.afk"]),
    ];
    runs.extend(COMMAND_WORDS.iter().map(|word| ("afkd", vec![*word])));

    let mut hits = Vec::new();
    for (binary, args) in &runs {
        let out = if *binary == "afk" {
            run_subcommand_args(dir.path(), args)
        } else {
            run_daemon_args(dir.path(), args)
        };
        let text = streams(&out);
        assert!(
            !text.trim().is_empty(),
            "`{binary} {args:?}` printed nothing"
        );
        for found in afkd_commands(&text) {
            hits.push(format!(
                "`{binary} {}` prints `{found}`:\n{text}",
                args.join(" ")
            ));
        }
    }
    assert!(hits.is_empty(), "{}", hits.join("\n"));
}

#[test]
fn a_planted_afkd_stop_is_caught() {
    let source = r#"fn say() {
    eprintln!("run afkd stop web");
    let a = "afkd self-update --nightly";
    let b = "afkd @orion top";
    let c = "afkd \
             stop";
    let d = "afkd <verb>";
    let e = format!("afkd {word}");
    let ok = ["afkd starts", "afkd.set_capacity", "@afkd/telegram", "afkd daemon.afk", "afkd @a/b", "afkd 1.2.3", "afkd [PATH]", "afkd {version}"];
}
#[cfg(test)]
mod tests {
    fn t() { let _ = "afkd stop web"; }
}
"#;
    assert_eq!(
        offenders("x.rs", &rust_text(source).literals),
        [
            "x.rs:2: run afkd stop web",
            "x.rs:3: afkd self-update --nightly",
            "x.rs:4: afkd @orion top",
            "x.rs:5: afkd",
            "x.rs:7: afkd <verb>",
            "x.rs:8: afkd {word}",
        ]
    );
    // A placeholder where the command word goes is caught, whichever one the text writes.
    for placeholder in PLACEHOLDERS {
        assert_eq!(
            afkd_commands(&format!("prefixed `afkd {placeholder}: `")),
            [format!("afkd {placeholder}")]
        );
    }
    // The daemon's own forms are not commands.
    assert_eq!(
        afkd_commands("afkd [PATH], afkd {version}, afkd <version>, afkd {CLIENT}"),
        Vec::<String>::new()
    );
    // The matcher's own reading: whole words, longest first.
    assert_eq!(
        afkd_commands("afkd runs, afkd run"),
        ["afkd runs", "afkd run"]
    );
    assert_eq!(afkd_commands("afkd self-update-x"), Vec::<String>::new());
    assert_eq!(
        afkd_commands("my-afkd stop, afkd/stop, afkd"),
        Vec::<String>::new()
    );
    // A wrapped comment of an asset is joined past its marker.
    let wrapped = [
        (1, "// see afkd".to_owned()),
        (2, "// run for more".to_owned()),
    ];
    assert_eq!(offenders("a.afk", &wrapped), ["a.afk:1: // see afkd"]);
    // So is one of a doc comment, a shell comment, a block comment and a quote.
    for (head, tail, marker) in [
        ("//! see afkd", "//! stop for more", "//!"),
        ("/// see afkd", "/// stop for more", "///"),
        ("# see afkd", "# stop for more", "#"),
        (" * see afkd", " * stop for more", "*"),
        ("> see afkd", "> stop for more", ">"),
    ] {
        let wrapped = [(1, head.to_owned()), (2, tail.to_owned())];
        assert_eq!(
            offenders("a.txt", &wrapped),
            [format!("a.txt:1: {}", head.trim())],
            "{marker}"
        );
    }
    // A wrapped line that does not continue into a command is not a hit.
    let tame = [
        (1, "//! see afkd".to_owned()),
        (2, "//! for more".to_owned()),
    ];
    assert_eq!(offenders("a.rs", &tame), Vec::<String>::new());
}
