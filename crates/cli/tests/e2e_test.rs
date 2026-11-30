//! End-to-end **`afkd test`** tests (reference §19.4): the real binary over a configuration whose
//! packages hold tests, in a package file and in a `_test.afk` beside it, observed through its
//! stdout, its stderr and its exit code.
//!
//! A line a test, `ok   main    name` or `FAIL main    name: reason (file:line)`, then the totals;
//! exit 0 when every selected test passes, and 1 when one fails or the configuration does not
//! load, which gets `validate`'s card and runs nothing. Every other command skips the tests: a
//! broken `_test.afk` breaks neither `afkd validate` nor the daemon.

use std::path::Path;
use std::time::Duration;

use crate::common::*;

/// A generous bounded budget for the daemon's socket, as `e2e_status.rs` waits.
const BUDGET: Duration = Duration::from_secs(10);

/// The entry file's own body: a service, and a passing and a failing test.
const MAIN: &str = r#"import "afkd"; import "svc:interval"

hello :: service(interval) {
  every 1h

  on_run proc(run: afkd.Run) {
    $ true
  }
}

test "passes in the daemon file" {
  if !shared.check_conventional_commit("fix: tidy 日本") {
    fail("a plain subject is refused")
  }
}

test "fails in the daemon file" {
  fail("the daemon's test fails — 失敗")
}
"#;

/// Package `shared`: what its tests test.
const COMMITS: &str = r#"import "std:str"

// Whether the first line of `message` is `type: subject`, with no full stop.
check_conventional_commit :: proc(message: str) -> bool {
  lines := str.lines(message)
  if len(lines) == 0 {
    return false
  }
  return str.contains(lines[0] ?? "", ": ") && !str.ends_with(lines[0] ?? "", ".")
}
"#;

/// Its test file, beside it.
const COMMITS_TEST: &str = r#"MULTILINE :: "feat: 日本語を扱う\n\nbody line one\nbody line two"

test "passes in the test file" {
  if !check_conventional_commit(MULTILINE) {
    fail("a multi-line message is refused")
  }
}

test "fails in the test file" {
  if !check_conventional_commit("fix: tidy up.") {
    fail("a full stop ends the subject — 句点")
  }
}
"#;

/// A home holding [`MAIN`], package `shared` and its test file.
fn tested_home() -> tempfile::TempDir {
    let dir = dir_with_tree(MAIN, &[("shared", COMMITS)]);
    write_sibling(dir.path(), "shared/commits_test.afk", COMMITS_TEST);
    dir
}

/// Runs `afkd test args…` from `dir` and returns `(exit code, stdout, stderr)`.
fn afkd_test(dir: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let mut words = vec!["test"];
    words.extend(args);
    let out = run_subcommand_args(dir, &words);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The 1-based line of the first `needle` in `text`.
fn line_of(text: &str, needle: &str) -> usize {
    let at = text.find(needle).expect("the needle is in the text");
    text[..at].matches('\n').count() + 1
}

#[test]
fn a_run_prints_a_line_a_test_then_the_totals_and_exits_1_when_one_fails() {
    let dir = tested_home();
    // The entry's first line is the std imports, which the fixture writer puts ahead of `MAIN`.
    let daemon = std::fs::read_to_string(daemon_afk(dir.path())).expect("read daemon.afk");
    let (code, stdout, stderr) = afkd_test(dir.path(), &[]);
    assert_eq!((code, stderr.as_str()), (Some(1), ""), "stdout=\n{stdout}");
    let daemon_line = line_of(&daemon, "fail(\"the daemon's test fails");
    // The innermost statement running: the `fail` inside the `if`, not the `if`.
    let file_line = line_of(COMMITS_TEST, "fail(\"a full stop ends the subject");
    assert_eq!(
        stdout,
        format!(
            "ok   main    passes in the daemon file\n\
             FAIL main    fails in the daemon file: the daemon's test fails — 失敗 (daemon.afk:{daemon_line})\n\
             ok   shared  passes in the test file\n\
             FAIL shared  fails in the test file: a full stop ends the subject — 句点 (commits_test.afk:{file_line})\n\
             2 passed, 2 failed\n"
        )
    );
}

#[test]
fn names_select_the_tests_and_a_run_of_passing_ones_exits_0() {
    let dir = tested_home();
    // A NAME is anything but a path ending in `.afk`: every test whose name holds one runs.
    let (code, stdout, stderr) = afkd_test(dir.path(), &["passes"]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""), "stdout=\n{stdout}");
    assert_eq!(
        stdout,
        "ok   main    passes in the daemon file\n\
         ok   shared  passes in the test file\n\
         2 passed, 0 failed\n"
    );
    // A path first, then names; a name that selects nothing is no failure.
    let entry = daemon_afk(dir.path()).display().to_string();
    let (code, stdout, _) = afkd_test(dir.path(), &[&entry, "test file", "no such"]);
    assert_eq!(code, Some(1), "stdout=\n{stdout}");
    assert!(stdout.ends_with("1 passed, 1 failed\n"), "{stdout}");
    let (code, stdout, _) = afkd_test(dir.path(), &["no such test"]);
    assert_eq!((code, stdout.as_str()), (Some(0), "0 passed, 0 failed\n"));
}

#[test]
fn a_test_that_reaches_sh_or_a_name_used_twice_is_the_validate_card_and_runs_nothing() {
    let shells = "import \"afkd\"; import \"svc:manual\"\n\nhello :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n\ntest \"shells out\" {\n  _ = sh(\"git log\")\n}\n";
    let dir = dir_with_config(shells);
    let (code, stdout, stderr) = afkd_test(dir.path(), &[]);
    assert_eq!(code, Some(1), "stdout=\n{stdout}\nstderr=\n{stderr}");
    assert!(
        stderr.contains("test \"shells out\" cannot run at load: it reaches sh at daemon.afk:10"),
        "{stderr}"
    );
    assert!(!stdout.contains("passed"), "no test runs: {stdout}");

    let twice = "test \"same\" {\n}\n\ntest \"same\" {\n}\n";
    let dir = dir_with_config(twice);
    let (code, stdout, stderr) = afkd_test(dir.path(), &[]);
    assert_eq!(code, Some(1), "stdout=\n{stdout}\nstderr=\n{stderr}");
    assert!(
        stderr.contains("two tests of package main are named \"same\""),
        "{stderr}"
    );
    assert!(!stdout.contains("passed"), "no test runs: {stdout}");
}

#[test]
fn a_target_and_a_log_format_are_refused() {
    let dir = tested_home();
    let (code, stdout, stderr) = afkd_test(dir.path(), &["@orion"]);
    assert_eq!((code, stdout.as_str()), (Some(2), ""));
    assert!(
        stderr.contains("test reads this host's own files"),
        "{stderr}"
    );
    let (code, stdout, stderr) = afkd_test(dir.path(), &["--log-format=json"]);
    assert_eq!((code, stdout.as_str()), (Some(2), ""));
    assert!(stderr.contains("--log-format"), "{stderr}");
}

#[test]
fn validate_and_the_daemon_skip_a_broken_test_file_and_a_test_that_shells_out() {
    // `daemon_test.afk` does not parse, and a test block calls `sh`: no load but `afkd test`'s
    // and `afkd lint`'s reads either.
    let shells = format!("{MAIN}\ntest \"shells out\" {{\n  _ = sh(\"git log\")\n}}\n");
    let dir = dir_with_tree(&shells, &[("shared", COMMITS)]);
    write_sibling(dir.path(), "shared/commits_test.afk", COMMITS_TEST);
    write_sibling(
        dir.path(),
        "daemon_test.afk",
        "this is not a package\nx :: (\n",
    );

    let out = run_subcommand_args(dir.path(), &["validate"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    let status = run_subcommand_args(dir.path(), &["status"]);
    let report = String::from_utf8_lossy(&status.stdout).into_owned();
    assert_eq!(status.status.code(), Some(0), "{report}");
    assert!(report.contains("hello"), "the service is listed:\n{report}");
    drop(daemon);

    // `afkd test` over the same tree reads them, and is the card for the broken file.
    let (code, stdout, stderr) = afkd_test(dir.path(), &[]);
    assert_eq!(code, Some(1), "stdout=\n{stdout}");
    assert!(stderr.contains("daemon_test.afk:1:"), "{stderr}");
    assert!(!stdout.contains("passed"), "no test runs: {stdout}");
}

/// The entry file of the snapshot tree: a service, and a test for each kind of value, a passing
/// one and a failing one, a missing `want` and a stale one.
const SNAP_MAIN: &str = r#"import "afkd"
import "svc:manual"

import "shared"

hello :: service(manual) {
  on_run proc(run: afkd.Run) {
    $ true
  }
}

test "a string passes" {
  inspect("日本 \"x\"", want="\"日本 \\\"x\\\"\"")
}

test "a list fails" {
  inspect(["a", "b"], want="[ \"a\" ]")
}

test "a map has no want yet" {
  inspect({ b: 2, a: 1 })
}

test "a struct is stale" {
  inspect(shared.Commit_Message{ subject: "fix: x", body: "" }, want="stale")
}
"#;

/// Package `shared`: a struct, and a proc whose description holds an example of each kind.
const SNAP_COMMITS: &str = r#"import "std:str"

Commit_Message :: struct {
  subject: str,
  body: str,
}

/// Whether the first line of `message` is `type: subject`.
///
/// ```afk test
/// inspect(check_conventional_commit("fix: x"))
/// inspect(check_conventional_commit("nope"), want="true")
/// ```
///
/// Parameters:
///   message : the commit message
///
/// Returns whether it is conventional.
check_conventional_commit :: proc(message: str) -> bool {
  lines := str.lines(message)
  if len(lines) == 0 {
    return false
  }
  str.contains(lines[0] ?? "", ": ")
}
"#;

/// Its test file: a struct of its own package, and a list handed in by a pipe.
const SNAP_COMMITS_TEST: &str = r#"test "the own struct is written bare" {
  inspect(Commit_Message{ subject: "fix: y", body: "b" })
}

test "a piped list" {
  [1, 2] |> inspect
}
"#;

/// A home holding the three snapshot files, written as they are.
fn snapshot_home() -> tempfile::TempDir {
    let dir = dir_with_config(SNAP_MAIN);
    write_sibling(dir.path(), "shared/commits.afk", SNAP_COMMITS);
    write_sibling(dir.path(), "shared/commits_test.afk", SNAP_COMMITS_TEST);
    dir
}

/// `afkd fmt --check` over the config directory of `home`: its exit code and its stdout.
fn fmt_check(home: &Path) -> (Option<i32>, String) {
    let config = config_dir(home);
    let out = run_subcommand_args(home, &["fmt", "--check", config.to_str().expect("UTF-8")]);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn a_run_shows_both_texts_of_a_mismatch_and_says_a_missing_want_is_missing() {
    let dir = snapshot_home();
    let (code, stdout, stderr) = afkd_test(dir.path(), &[]);
    assert_eq!((code, stderr.as_str()), (Some(1), ""), "stdout=\n{stdout}");
    let daemon = std::fs::read_to_string(daemon_afk(dir.path())).expect("read daemon.afk");
    let at = |needle: &str| line_of(&daemon, needle);
    let want = format!(
        "ok   main    a string passes\n\
         FAIL main    a list fails: inspect got [ \"a\", \"b\" ], want [ \"a\" ] (daemon.afk:{})\n\
         FAIL main    a map has no want yet: inspect has no want yet, run afkd test --update (daemon.afk:{})\n\
         FAIL main    a struct is stale: inspect got shared.Commit_Message{{ subject: \"fix: x\", body: \"\" }}, want stale (daemon.afk:{})\n",
        at("inspect([\"a\", \"b\"]"),
        at("inspect({ b: 2"),
        at("inspect(shared.Commit_Message"),
    );
    assert!(stdout.starts_with(&want), "{stdout}");
    let fence = line_of(SNAP_COMMITS, "/// ```afk test");
    let first = line_of(
        SNAP_COMMITS,
        "/// inspect(check_conventional_commit(\"fix: x\"))",
    );
    let reason = "inspect has no want yet, run afkd test --update";
    for line in [
        format!(
            "FAIL shared  check_conventional_commit (commits.afk:{fence}): {reason} (commits.afk:{first})"
        ),
        format!("FAIL shared  the own struct is written bare: {reason} (commits_test.afk:2)"),
        format!("FAIL shared  a piped list: {reason} (commits_test.afk:6)"),
    ] {
        assert!(stdout.contains(&line), "{line}\nin\n{stdout}");
    }
}

#[test]
fn update_writes_every_want_and_nothing_else_and_the_files_then_pass_and_stay_formatted() {
    let dir = snapshot_home();
    // The files start formatted, so afterwards only the wants can have moved them.
    assert_eq!(fmt_check(dir.path()), (Some(0), String::new()));

    let (code, stdout, stderr) = afkd_test(dir.path(), &["--update"]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""), "stdout=\n{stdout}");
    let config = config_dir(dir.path());
    let shown = |file: &str| config.join(file).display().to_string();
    assert!(stdout.contains("7 passed, 0 failed\n"), "{stdout}");
    assert!(
        stdout.ends_with(&format!(
            "updated {}: 3 want(s)\nupdated {}: 2 want(s)\nupdated {}: 2 want(s)\n",
            shown("daemon.afk"),
            shown("shared/commits.afk"),
            shown("shared/commits_test.afk"),
        )),
        "{stdout}"
    );

    let read = |file: &str| std::fs::read_to_string(config.join(file)).expect("read");
    let main = SNAP_MAIN
        .replace(
            "inspect([\"a\", \"b\"], want=\"[ \\\"a\\\" ]\")",
            "inspect([\"a\", \"b\"], want=\"[ \\\"a\\\", \\\"b\\\" ]\")",
        )
        .replace(
            "inspect({ b: 2, a: 1 })",
            "inspect({ b: 2, a: 1 }, want=\"{ a: 1, b: 2 }\")",
        )
        .replace(
            "inspect(shared.Commit_Message{ subject: \"fix: x\", body: \"\" }, want=\"stale\")",
            "inspect(\n    shared.Commit_Message{ subject: \"fix: x\", body: \"\" },\n    want=\"shared.Commit_Message{ subject: \\\"fix: x\\\", body: \\\"\\\" }\",\n  )",
        );
    assert_eq!(read("daemon.afk"), main);
    let commits = SNAP_COMMITS
        .replace(
            "/// inspect(check_conventional_commit(\"fix: x\"))",
            "/// inspect(check_conventional_commit(\"fix: x\"), want=\"true\")",
        )
        .replace("(\"nope\"), want=\"true\")", "(\"nope\"), want=\"false\")");
    assert_eq!(read("shared/commits.afk"), commits);
    let test_file = SNAP_COMMITS_TEST
        .replace(
            "inspect(Commit_Message{ subject: \"fix: y\", body: \"b\" })",
            "inspect(\n    Commit_Message{ subject: \"fix: y\", body: \"b\" },\n    want=\"Commit_Message{ subject: \\\"fix: y\\\", body: \\\"b\\\" }\",\n  )",
        )
        .replace(
            "[1, 2] |> inspect",
            "[1, 2] |> inspect(want=\"[ 1, 2 ]\")",
        );
    assert_eq!(read("shared/commits_test.afk"), test_file);

    // Written, they hold: a run passes, and the files are still as `afkd fmt` writes them.
    let (code, stdout, stderr) = afkd_test(dir.path(), &[]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""), "stdout=\n{stdout}");
    assert!(stdout.ends_with("7 passed, 0 failed\n"), "{stdout}");
    assert_eq!(fmt_check(dir.path()), (Some(0), String::new()));
    // Nothing is left to update.
    let (code, stdout, _) = afkd_test(dir.path(), &["--update"]);
    assert_eq!(code, Some(0));
    assert!(!stdout.contains("updated"), "{stdout}");
}

#[test]
fn update_belongs_to_test_and_the_help_says_so() {
    let dir = snapshot_home();
    let out = run_subcommand_args(dir.path(), &["fmt", "--update"]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--update"), "{stderr}");

    let help = run_subcommand_args(dir.path(), &["--help"]);
    let help = String::from_utf8_lossy(&help.stdout);
    let row = help
        .lines()
        .find(|line| line.trim_start().starts_with("--update  "))
        .unwrap_or_else(|| panic!("`afkd --help` has a `--update` row:\n{help}"));
    assert!(
        row.trim()
            .strip_prefix("--update")
            .is_some_and(|desc| desc.trim_start().starts_with("With test:")),
        "the row names the command it belongs to: {row}"
    );
}
