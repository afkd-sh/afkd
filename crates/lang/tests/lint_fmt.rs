//! `afkd lint` and `afkd fmt` over a config tree held in memory (`afkd_lang::lint`,
//! `afkd_lang::fmt`), as a caller with no disk runs them.

use afkd_lang::fence::{Found, Plugins};
use afkd_lang::fmt::{format_tree, FmtFault, FmtOutcome};
use afkd_lang::lint::lint_tree;
use afkd_lang::{format, format_settings};

use crate::support;

/// The tree `files` as `(path, text)` pairs.
fn tree(files: &[(&str, &str)]) -> Vec<(String, String)> {
    files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect()
}

/// Every finding `lint_tree` gives for `files`, with no plugin installed and no variable set.
fn lint(files: &[(&str, &str)]) -> Vec<Found> {
    let plugins = Plugins::new(&[], support::agents()).expect("no stand-in to read");
    lint_tree(&tree(files), &plugins, &|_| None)
}

/// Each finding's rule, file and 1-based line.
fn placed(found: &[Found]) -> Vec<(&str, &str, usize)> {
    found
        .iter()
        .map(|f| {
            let rule = f.diagnostic.lint.map_or("(none)", |lint| lint.name());
            let line = f.file.position(f.diagnostic.span.start).line;
            (rule, f.file.path(), line)
        })
        .collect()
}

#[test]
fn lint_tree_lints_an_in_memory_tree() {
    // A line of wide glyphs past the margin, a stray `// fmt: on`, a dropped call value and a
    // PascalCase type in the entry file, and a redundant `as` in a package it imports. Rule
    // order puts the type's finding, two lines up, after the others in its file.
    let long = format!("// 夜間ビルド {}", "日".repeat(92));
    let daemon = format!(
        "import \"afkd\"; import \"service:manual\"\nimport \"jobs\"\n\n{long}\n\n\
         DeployTarget :: struct {{\n  path: str,\n}}\n\nnotes :: service(manual) {{\n  \
         on_run proc(run: afkd.Run) {{\n    // fmt: on\n    sh(\"echo 媒体 ✓\")\n    \
         target := DeployTarget{{ path: \"/srv/リポ\" }}\n    jobs.ship(target.path)\n  }}\n}}\n"
    );
    let jobs = "import \"std:fs\" as fs\n\nship :: proc(path: str) {\n  \
                _ = fs.write_file(\"#{path}/ノート.md\", \"夜間 ✓\")\n}\n";
    let found = lint(&[("daemon.afk", &daemon), ("jobs/jobs.afk", jobs)]);
    assert_eq!(
        placed(&found),
        [
            ("line-length", "daemon.afk", 4),
            ("fmt-marker", "daemon.afk", 12),
            ("unused-value", "daemon.afk", 13),
            ("pascal-case", "daemon.afk", 6),
            ("redundant-as", "jobs/jobs.afk", 1),
        ],
        "{found:#?}"
    );
    // The message is the checker's, without the rule's name; `named` leads with it.
    let first = &found[0].diagnostic;
    assert_eq!(
        first.message,
        "line is 101 characters long, over the limit of 100"
    );
    assert_eq!(
        first.clone().named().render(&found[0].file).lines().next(),
        Some(
            "daemon.afk:4:101: warning: line-length: line is 101 characters long, over the \
             limit of 100"
        )
    );
}

#[test]
fn lint_tree_takes_skipped_service_from_the_by_hand_pass() {
    // A file with `main` beside a service: the daemon's load reports nothing, and the load by
    // hand skips the service once.
    let found = lint(&[(
        "daemon.afk",
        "import \"afkd\"; import \"service:manual\"\n\nmain :: proc() {\n  $ echo 日本\n}\n\n\
         tick :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ echo 工作\n  }\n}\n",
    )]);
    assert_eq!(
        placed(&found),
        [("skipped-service", "daemon.afk", 7)],
        "{found:#?}"
    );
    assert_eq!(
        found[0].diagnostic.message,
        "tick is a service and is skipped when the file runs as a script"
    );
}

#[test]
fn format_tree_formats_each_file_by_its_printer() {
    // A package file with a misaligned trailing comment and wide glyphs, a plugin's config file
    // the package printer cannot read, and a package file that does not parse.
    let daemon = "A :: 1   // 夜間ビルド\nLONG_NAME :: \"媒体 ✓ ingest\" // ok\n";
    let settings = "board   \"媒体 — ingest\"\ntoken \"REPLACE_ME\"   // 秘密\n";
    let broken = "// 夜間ビルド\nTOOLS :: [ \"Bash\",\nA :: 1\n";
    let files = tree(&[
        ("daemon.afk", daemon),
        ("plugins/@acme/kanban.afk", settings),
        ("jobs/broken.afk", broken),
    ]);
    assert!(
        format(settings, support::agents()).is_err(),
        "the package printer cannot read a settings file"
    );

    let formatted = format_tree(&files, support::agents());
    let outcomes: Vec<(&str, &FmtOutcome)> = formatted
        .report
        .files
        .iter()
        .map(|f| (f.path.as_str(), &f.outcome))
        .collect();
    let [(_, FmtOutcome::Changed), (_, FmtOutcome::Changed), (_, FmtOutcome::Faulted(fault))] =
        outcomes.as_slice()
    else {
        panic!("{outcomes:#?}");
    };
    let FmtFault::Syntax(lines) = fault else {
        panic!("{fault:?}");
    };
    assert!(lines[0].starts_with("jobs/broken.afk:3:"), "{lines:?}");
    let paths: Vec<&str> = outcomes.iter().map(|(path, _)| *path).collect();
    assert_eq!(
        paths,
        ["daemon.afk", "plugins/@acme/kanban.afk", "jobs/broken.afk"]
    );
    assert!(formatted.report.changed() && formatted.report.faulted());

    assert_eq!(
        formatted.files,
        tree(&[
            ("daemon.afk", &format(daemon, support::agents()).unwrap()),
            (
                "plugins/@acme/kanban.afk",
                &format_settings(settings, support::agents()).unwrap()
            ),
            ("jobs/broken.afk", broken),
        ])
    );
}
