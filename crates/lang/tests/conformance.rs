//! The language's conformance suite: one folder of small `.afkd` cases, each checked by
//! the whole `afkd validate` pipeline ([`fence::check`] over an in-memory tree), and
//! this runner of the cases that check, beside the system crate's of the cases that run.
//!
//! A case lives in `tests/conformance/<topic>/`. It is one `.afkd` file, the tree's
//! `daemon.afkd`, or a directory holding a package tree whose entry is `daemon.afkd`.
//! Every case sits in a topic folder: `lexical/`, `syntax/`, `shell/`, `names/`,
//! `packages/`, `constants/`, `types/`, `schemas/` (a user schema and its instances,
//! §5.11), `calls/`, `procs/`, `agents/` (a session, §9.5), `scopes/`, `slots/`,
//! `services/`, `daemon/`, `config_files/` (a plugin's config file, §16.4),
//! `diagnostics/` (one mistake, one error, and other languages' habits, §18), and `run/`
//! (the cases that run).
//!
//! Every case sees the same installed plugins: the docs' stand-ins and
//! [`TEST_PLUGINS`]. A directory case may install its own beside them, each as
//! `plugins/@scope/name/afkd-plugin.toml`, where afkd reads a manifest: that plugin is
//! installed for this case alone, in place of a shared one of the same name, with the
//! shape its `shape = "…"` line names. The manifest is not part of the tree checked. Its
//! environment holds only `HOME`, [`fence::DOC_HOME`], and what its `// env:` lines set.
//!
//! The entry's first line says what the case expects:
//!
//! - `// case: check` validates with no diagnostic, warnings included;
//! - `// case: fail` gives exactly the diagnostics its markers name;
//! - `// case: run` validates with no error and exactly the warnings its markers name,
//!   then runs, and its output matches its golden.
//!
//! A run case runs the `on_run` of its one `service(manual)` once, with the real
//! evaluator, the real `/bin/sh` and the real disk in an empty temporary directory, and no
//! daemon; it declares no agent, since none can answer. Its golden `<name>.out` sits
//! beside the case file or directory `<name>`: the stdout of its commands in the order
//! they wrote it (`$` lines, `$` values and `sh` calls, captured or not; stderr is
//! dropped), then `fail: <reason>` on a line of its own when the run failed, the reason as
//! the run's fault reads, `daemon.afkd:<line>: …`. This is Go's `test/` `// run` and its
//! `.out`, and Rust's UI tests' `run-pass` with a `.run.stdout`. `AFKD_BLESS=1` rewrites
//! the goldens instead of comparing them. Those cases run in
//! `crates/system/tests/conformance_run.rs`, where the evaluator and the real shell are
//! reachable (the engine depends on this crate); this file's runner checks the others,
//! and both read cases through `tests/conformance_cases/`. A case prints nothing of the
//! host: no path, no shell's own error text.
//!
//! An optional second line, `// spec: 7.11, 2.3`, names the sections of
//! `docs/lang-v2.md` the case covers; each must be a heading there. Any number of
//! `// env: NAME=value` lines follow, one after another, each setting a variable for the
//! case, its value the rest of the line, verbatim and possibly empty; one that sets
//! `HOME` replaces the default. A run case has none, as its run reads the real
//! environment. These are compiletest's `//@ rustc-env:` and
//! `//@ aux-build:`.
//!
//! A marker claims one diagnostic on its line, as Rust's UI tests and Go's `test/` do:
//!
//! ```text
//! X :: [ 1 2 ] // error: missing `,` between list items // hint: separate list items
//! ```
//!
//! `error:` or `warning:` opens a marker, its text a substring of the message; `hint:`
//! and `note:` after it each claim a substring of one of that diagnostic's labels of the
//! kind, its location included. Two diagnostics on one line are two markers in one
//! comment: `// error: a // error: b`. Where a trailing comment cannot go (a `$` line,
//! whose rest is the shell's; inside a backtick string; an unterminated string) the
//! marker is `// error-next:` (or `// warning-next:`) on a line of its own above, and
//! claims a diagnostic on the next line that is not itself such a line, one past the
//! last line included. A diagnostic at the entry's line 1, which no line above can
//! reach, is claimed by a marker after the kind: `// case: fail // error: …`. Markers
//! are found in the raw text, so they work where lexing does not. The line is compared,
//! never the column; `catalogue.txt` pins each kind's full rendering once.
//!
//! Markers claim diagnostics greedily in source order, so where two markers on a line
//! could claim the same diagnostic the more specific goes first. Every diagnostic must
//! be claimed and every marker hit; the runner reports every miss of every case at once,
//! each at its path and line.
//!
//! The porting rule: a test whose substance is "this source is valid" or "this source
//! gives this error" is a case here, not Rust. A test of an API rather than the language
//! (a token stream, the syntax tree, spans, how a diagnostic renders) stays Rust.

mod conformance_cases;

use std::path::Path;

use afkd_lang::fence::{check_tree, Plugins, DOC_HOME, ENTRY_FILE};
use afkd_lang::PluginShape;

use conformance_cases::{
    case, cases, check_case, header, installed, markers, own_plugin, shared, verdict, Case, Kind,
    ROOT, SHOWN_ROOT,
};

/// Checks every case of `kind`, which does not run, and reports every case that could not be read, panicking
/// with every failure at once.
fn run(kind: Kind) {
    let shared = shared();
    let plugins = installed(&shared, &[]).unwrap_or_else(|err| panic!("{err}"));
    let mut failures = Vec::new();
    let mut ran = 0;
    for case in cases(Path::new(ROOT)) {
        match case {
            Ok(case) if case.kind == kind => {
                ran += 1;
                let found = match case.plugins.is_empty() {
                    true => check_case(&case, &plugins),
                    false => match installed(&shared, &case.plugins) {
                        Ok(own) => check_case(&case, &own),
                        Err(problem) => {
                            failures.push(format!("{}: {problem}", case.shown));
                            continue;
                        }
                    },
                };
                failures.extend(verdict(&case, &found));
            }
            Ok(_) => {}
            Err(problem) => failures.push(problem),
        }
    }
    assert!(ran > 0, "no {kind:?} case under {SHOWN_ROOT}");
    assert!(
        failures.is_empty(),
        "{} failure(s) in {ran} {kind:?} case(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn check_cases() {
    run(Kind::Check);
}

#[test]
fn fail_cases() {
    run(Kind::Fail);
}

/// The failures of the in-memory case `text`, shown as `tests/conformance/t/x.afkd`.
fn failures_of(text: &str) -> Vec<String> {
    let shown = "tests/conformance/t/x.afkd";
    let (kind, env) = match header(shown, text) {
        Ok(header) => header,
        Err(problem) => return vec![problem],
    };
    let case = Case {
        path: Path::new(ROOT).join("t/x.afkd"),
        shown: shown.to_string(),
        files: vec![(ENTRY_FILE.to_string(), text.to_string())],
        kind,
        env,
        plugins: Vec::new(),
    };
    verdict(&case, &check_case(&case, &plugins()))
}

/// Every case's plugins, installed.
fn plugins() -> Plugins {
    installed(&shared(), &[]).unwrap_or_else(|err| panic!("{err}"))
}

#[test]
fn a_wrong_marker_and_an_unclaimed_diagnostic_are_both_reported() {
    let failures = failures_of("// case: fail\n\nX :: 1_ // error: invalid duration\n");
    assert_eq!(
        failures,
        [
            "tests/conformance/t/x.afkd:3: marker not hit: error: invalid duration",
            "tests/conformance/t/x.afkd:3: unclaimed: error: invalid number `1_` \
             // hint: `_` goes between two digits, as in `1_000`",
        ]
    );
    // Right text, wrong line: a line is compared, not just the message.
    let failures = failures_of("// case: fail\n// error-next: invalid number\n\nX :: 1_\n");
    assert_eq!(failures.len(), 2, "{failures:#?}");
    assert!(failures[0].starts_with("tests/conformance/t/x.afkd:3: marker not hit"));
    assert!(failures[1].starts_with("tests/conformance/t/x.afkd:4: unclaimed"));
}

#[test]
fn next_markers_hints_and_two_markers_on_a_line_claim_their_diagnostics() {
    // An `error-next` above a `$` line, whose rest is the shell's; two errors on one
    // line, each with its hint; and an `error-next` on the last line, claiming the line
    // past it, where an expression cut off by the end of the file is reported.
    let clean = "// case: fail
import \"core\"; import \"core:manual\"

s :: service(manual) {
  on_run(run: core.Run) {
    // error-next: invalid identifier `名前` // hint: ASCII letters
    $ echo \"日本 🦀 #{名前}\"
    x := run & run @ run // error: unexpected `&` // hint: `&&` // error: unexpected character `@`
  }
}

X :: (1 +
// error-next: expected an expression, found the end of the file
";
    assert_eq!(
        failures_of(clean),
        Vec::<String>::new(),
        "{:#?}",
        check_tree(&[(ENTRY_FILE.into(), clean.into())], &plugins(), &|name| {
            (name == "HOME").then(|| DOC_HOME.to_string())
        })
        .iter()
        .map(|f| f.diagnostic.render(&f.file))
        .collect::<Vec<_>>()
    );
    // A wrong hint fragment misses, and leaves its diagnostic unclaimed.
    let failures = failures_of(&clean.replace("// hint: `&&`", "// hint: `||`"));
    assert_eq!(failures.len(), 2, "{failures:#?}");
    assert!(failures[0].starts_with(
        "tests/conformance/t/x.afkd:8: marker not hit: error: unexpected `&` // hint: `||`"
    ));
    assert!(
        failures[1].starts_with("tests/conformance/t/x.afkd:8: unclaimed: error: unexpected `&`")
    );
    // A file ending in no line break: the `-next` marker's line is the last one.
    let failures = failures_of("// case: fail\n// error-next: unterminated string\nX :: \"open");
    assert_eq!(failures, Vec::<String>::new());
}

#[test]
fn a_check_case_with_a_diagnostic_or_a_marker_and_a_bad_header_fail() {
    assert_eq!(
        failures_of("// case: check\nX :: 1\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        failures_of("// case: check\nX :: 1_\n"),
        [
            "tests/conformance/t/x.afkd:2: unclaimed: error: invalid number `1_` \
          // hint: `_` goes between two digits, as in `1_000`"
        ]
    );
    assert_eq!(
        failures_of("// case: check\nX :: 1 // error: nothing\n"),
        ["tests/conformance/t/x.afkd:2: a check case carries a marker: error: nothing"]
    );
    assert_eq!(
        failures_of("// case: fail\nX :: 1\n"),
        ["tests/conformance/t/x.afkd:1: a fail case carries no marker"]
    );
    assert_eq!(
        failures_of("// case: walk\nX :: 1\n"),
        ["tests/conformance/t/x.afkd:1: unknown case kind `walk`"]
    );
    assert_eq!(
        failures_of("X :: 1\n"),
        ["tests/conformance/t/x.afkd:1: no `// case: check|fail|run` line"]
    );
    assert_eq!(
        failures_of("// case: check\n// spec: 7.11, 99.9\nX :: 1\n"),
        ["tests/conformance/t/x.afkd:2: docs/lang-v2.md has no section `99.9`"]
    );
    assert_eq!(
        failures_of("// case: fail\nX :: 1_ // hint: digits // error:\n"),
        [
            "tests/conformance/t/x.afkd:2: `hint:` follows no `error:` or `warning:`",
            "tests/conformance/t/x.afkd:2: `error:` has no text",
            "tests/conformance/t/x.afkd:2: unclaimed: error: invalid number `1_` \
             // hint: `_` goes between two digits, as in `1_000`",
        ]
    );
}

#[test]
fn an_env_line_sets_a_variable_for_its_case() {
    let daemon = |password_line: &str| {
        format!(
            "import \"core:env\"\n\ndaemon {{\n  listen   \"0.0.0.0:8788\"\n  {password_line}\n}}\n"
        )
    };
    let read = "password env.get(\"P\")";
    // Unset, as every variable but HOME is.
    let unset = format!(
        "// case: fail\n{}",
        daemon(&format!("{read} // error: password is nil: P is unset"))
    );
    assert_eq!(failures_of(&unset), Vec::<String>::new());
    // Set, the value the rest of the line, spaces and all.
    let set = format!("// case: check\n// env: P=s3cret ✓ 日本\n{}", daemon(read));
    assert_eq!(failures_of(&set), Vec::<String>::new());
    assert_eq!(
        failures_of(&set.replace("// env: P=s3cret ✓ 日本\n", "")),
        [
            "tests/conformance/t/x.afkd:6: unclaimed: error: password is nil: P is unset \
          // note: only password nil, written as the value, binds unauthenticated, so no \
          environment variable can open the endpoint \
          // hint: set P, or write password nil to bind unauthenticated"
        ]
    );
    // Set but empty, after a spec line.
    let empty = format!(
        "// case: fail\n// spec: 17.1\n// env: P=\n{}",
        daemon(&format!(
            "{read} // error: password is empty: P is set but empty"
        ))
    );
    assert_eq!(failures_of(&empty), Vec::<String>::new());
}

#[test]
fn a_marker_on_the_case_line_claims_line_one() {
    // A one-file case's line 1 is its header, so no check can report there; a directory
    // case's `config_files/a_required_key_with_no_config_file/` claims a real one.
    let text = "// case: fail // error: x // hint: y\nX :: 1\n";
    let (kind, env) = header("t.afkd", text).expect("the header reads");
    assert_eq!((kind, env), (Kind::Fail, Vec::new()));
    let markers = markers(text).expect("the markers read");
    assert_eq!(markers.len(), 1, "{markers:#?}");
    assert_eq!(markers[0].line, 1);
    assert_eq!(markers[0].written(), "error: x // hint: y");
    assert_eq!(
        failures_of("// case: check // error: x\nX :: 1\n"),
        ["tests/conformance/t/x.afkd:1: a check case carries a marker: error: x"]
    );
}

#[test]
fn a_malformed_env_line_is_reported() {
    for line in ["// env: =x", "// env: NOEQUALS"] {
        assert_eq!(
            failures_of(&format!("// case: check\n// spec: 17.1\n{line}\nX :: 1\n")),
            ["tests/conformance/t/x.afkd:3: an env line is NAME=value"],
            "{line}"
        );
    }
}

#[test]
fn a_cases_own_plugin_is_named_by_its_path_and_shaped_by_its_manifest() {
    let shown = "tests/conformance/t/x";
    let companion = "version = \"1.0.0\"\nproto = 2\nshape = \"companion\"\n";
    let plugin = own_plugin(shown, "plugins/@local/日本/afkd-plugin.toml", companion)
        .expect("a manifest under plugins/")
        .expect("it reads");
    assert_eq!(
        (plugin.install.as_str(), plugin.shape),
        ("@local/日本", PluginShape::Companion)
    );
    // Any other file is the tree's.
    assert!(own_plugin(shown, "plugins/@local/quiet.afkd", "port 1\n").is_none());
    assert!(own_plugin(shown, "afkd-plugin.toml", companion).is_none());
    for path in [
        "plugins/local/quiet/afkd-plugin.toml",
        "plugins/@local/afkd-plugin.toml",
        "plugins/@local/a/b/afkd-plugin.toml",
    ] {
        assert_eq!(
            own_plugin(shown, path, companion).map(|plugin| plugin.err()),
            Some(Some(format!(
                "{shown}/{path}: a case's own plugin is plugins/@scope/name/afkd-plugin.toml"
            ))),
            "{path}"
        );
    }
    for manifest in ["version = \"1.0.0\"\n", "shape = \"engine\"\n"] {
        assert!(
            own_plugin(shown, "plugins/@local/quiet/afkd-plugin.toml", manifest)
                .is_some_and(|plugin| plugin.is_err()),
            "{manifest}"
        );
    }
}

#[test]
fn a_golden_sits_beside_its_run_case_and_nowhere_else() {
    let root = tempfile::tempdir().expect("a temp dir");
    let topic = root.path().join("run");
    std::fs::create_dir_all(topic.join("in_a_tree")).unwrap();
    let write = |name: &str, text: &str| std::fs::write(topic.join(name), text).unwrap();
    let run = "// case: run\nX :: 1\n";
    write("prints.afkd", run);
    write("prints.out", "日本 ✓\n");
    write("in_a_tree/daemon.afkd", run);
    write("in_a_tree.out", "");
    write("checks.afkd", "// case: check\nX :: 1\n");
    write("checks.out", "");
    write("gone.out", "");
    let read = cases(root.path());
    let problems: Vec<&String> = read.iter().filter_map(|case| case.as_ref().err()).collect();
    assert_eq!(
        problems,
        [
            "tests/conformance/run/checks.out: a golden beside a case that does not run: \
             only a run case has one",
            "tests/conformance/run/gone.out: a golden with no case beside it",
        ]
    );
    let goldens: Vec<_> = read
        .iter()
        .flatten()
        .filter(|case| case.kind == Kind::Run)
        .map(|case| case.golden())
        .collect();
    assert_eq!(
        goldens,
        [topic.join("in_a_tree.out"), topic.join("prints.out")]
    );
    // One case read, not one per file: the golden is no case of its own.
    assert_eq!(read.len(), 5, "{problems:#?}");
    assert!(case(root.path(), &topic.join("prints.out")).is_err());
}

#[test]
fn a_run_case_takes_warnings_but_no_error_and_no_env_line() {
    let site = |body: &str| {
        format!(
            "import \"core\"; import \"core:manual\"\n\nsite :: service(manual) {{\n  \
             on_run(run: core.Run) {{\n    {body}\n  }}\n}}\n"
        )
    };
    // No marker, and a claimed warning: both read clean.
    assert_eq!(
        failures_of(&format!("// case: run\n{}", site("$ echo 日本"))),
        Vec::<String>::new()
    );
    let bare = "sh(\"exit 3\") // warning: is never used";
    assert_eq!(
        failures_of(&format!("// case: run\n{}", site(bare))),
        Vec::<String>::new()
    );
    // An unclaimed warning is a miss, as in a fail case.
    let failures = failures_of(&format!("// case: run\n{}", site("sh(\"exit 3\")")));
    assert_eq!(failures.len(), 1, "{failures:#?}");
    assert!(
        failures[0].starts_with("tests/conformance/t/x.afkd:6: unclaimed: warning: "),
        "{failures:#?}"
    );
    // An error marker is no run case's, even where it is hit.
    let failures = failures_of(&format!(
        "// case: run\n{}",
        site("x := 1 + 0.5 // error: cannot apply +")
    ));
    assert_eq!(
        failures[0],
        "tests/conformance/t/x.afkd:6: a run case expects no error, so make it a fail case: \
         error: cannot apply +"
    );
    assert_eq!(
        failures_of("// case: run\n// spec: 7.9\n// env: P=1\nX :: 1\n"),
        [
            "tests/conformance/t/x.afkd:3: a run case takes no env line: its run reads the \
             real environment"
        ]
    );
}
