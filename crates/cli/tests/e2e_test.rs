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
  return str.contains(lines[0], ": ") && !str.ends_with(lines[0], ".")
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
