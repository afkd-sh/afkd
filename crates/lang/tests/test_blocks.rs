//! Test blocks and `_test.afk` files (reference §19): what a test sees, what it may reach,
//! how it is checked and how `Tests::Run` runs it. The errors of the grammar are in
//! `syntax_errors.rs`, the loader's in `packages.rs`.

use afkd_lang::Tests;

use crate::support::{build_ir_tests, config_dir, typecheck_tests};

/// The line of the first `needle` in `src`, from 1.
fn line_of(src: &str, needle: &str) -> usize {
    let at = src.find(needle).expect("the needle is in the source");
    src[..at].matches('\n').count() + 1
}

/// Package `shared`: a constant, two procs, and a test of its own.
const COMMITS: &str = r#"import "std:str"

LIMIT :: 72

// Whether the first line of `message` is `type: subject`, with no full stop.
check_conventional_commit :: proc(message: str) -> bool {
  lines := str.lines(message)
  if len(lines) == 0 {
    return false
  }
  return str.contains(lines[0] ?? "", ": ") && !str.ends_with(lines[0] ?? "", ".") && len(lines[0] ?? "") <= LIMIT
}

require_conventional :: proc(message: str) {
  if !check_conventional_commit(message) {
    fail("not a conventional commit: #{message}")
  }
}

test "accepts a subject of the limit's length" {
  _ = fixture_message()
}
"#;

/// Its test file: a constant and a proc only tests see, and the tests that run.
const COMMITS_TEST: &str = r#"import "std:str"

MULTILINE :: "feat: 日本語を扱う\n\nbody line one\nbody line two"

subject_of :: proc(message: str) -> str {
  return str.lines(message)[0] ?? ""
}

fixture_message :: proc() -> str {
  return MULTILINE
}

test "accepts a multi-line message" {
  if !check_conventional_commit(MULTILINE) {
    fail("the subject is conventional: #{subject_of(MULTILINE)}")
  }
}

test "rejects a full stop" {
  if check_conventional_commit("fix: tidy up.") {
    fail("a full stop ends the subject")
  }
}

test "rejects an empty message" {
  if check_conventional_commit("") {
    fail("an empty message has no subject")
  }
}

test "fails on purpose" {
  fail("this one fails — 日本")
}

test "divides by zero" {
  zero := len("")
  _ = 1 / zero
}

test "loops past the steps" {
  mut n := 0
  for i in 0..<2000000 {
    n = n + i
  }
}

test "passes after the loop" {
  _ = fixture_message()
}
"#;

/// The entry file: a service, and two tests of package main.
const DAEMON: &str = r#"import "afkd"; import "svc:manual"

import "shared"

hello :: service(manual) {
  on_run proc(_run: afkd.Run) {
    $ echo 日本
  }
}

test "main passes" {
  if !shared.check_conventional_commit("fix: x") {
    fail("a plain subject is refused")
  }
}

test "main fails inside a proc" {
  shared.require_conventional("no colon here — 日本")
}
"#;

fn tree() -> tempfile::TempDir {
    config_dir(&[
        ("daemon.afk", DAEMON),
        ("shared/commits.afk", COMMITS),
        ("shared/commits_test.afk", COMMITS_TEST),
    ])
}

#[test]
fn a_test_and_a_test_file_see_the_packages_names_and_the_package_sees_not_theirs() {
    // A test of `commits.afk` sees the test file's proc, a test file's proc sees the
    // package's names and its own, and nothing is run under `Check`.
    let dir = tree();
    let (report, ran) = typecheck_tests(dir.path(), Tests::Check);
    assert_eq!(report, "");
    assert_eq!(ran, Vec::<String>::new());
}

#[test]
fn a_package_file_naming_a_test_files_proc_gets_an_unknown_name() {
    let dir = config_dir(&[
        (
            "daemon.afk",
            "import \"shared\"\n\nX :: shared.MULTILINE\n\nconsult :: proc() -> str {\n  return shared.fixture_message()\n}\n",
        ),
        (
            "shared/commits.afk",
            "bad :: proc() -> str {\n  return fixture_message()\n}\n",
        ),
        (
            "shared/commits_test.afk",
            "MULTILINE :: \"feat: 日本\"\n\nfixture_message :: proc() -> str {\n  return MULTILINE\n}\n\ntest \"t\" {\n  _ = fixture_message()\n}\n",
        ),
    ]);
    let (report, _) = typecheck_tests(dir.path(), Tests::Check);
    for said in [
        "commits.afk:2:10: error: unknown name \"fixture_message\"\n",
        "daemon.afk:3:13: error: package shared has no name \"MULTILINE\"\n",
        "daemon.afk:6:17: error: package shared has no name \"fixture_message\"\n",
    ] {
        assert!(report.contains(said), "{said}\n{report}");
    }
    assert_eq!(report.matches(": error: ").count(), 3, "{report}");
    // No hint offers a name only the test file has.
    assert!(!report.contains("did you mean"), "{report}");
}

#[test]
fn a_test_of_another_package_gets_no_name_from_a_test_file() {
    // A test sees the test files of its own package only.
    let dir = config_dir(&[
        (
            "daemon.afk",
            "import \"shared\"\n\ntest \"t\" {\n  _ = shared.fixture_message()\n}\n",
        ),
        (
            "shared/commits.afk",
            "fine :: proc() -> str {\n  return \"x\"\n}\n",
        ),
        (
            "shared/commits_test.afk",
            "fixture_message :: proc() -> str {\n  return \"y\"\n}\n\ntest \"own\" {\n  _ = fixture_message()\n}\n",
        ),
    ]);
    let (report, _) = typecheck_tests(dir.path(), Tests::Check);
    let said = "daemon.afk:4:14: error: package shared has no name \"fixture_message\"\n";
    assert!(report.starts_with(said), "{report}");
    assert_eq!(report.matches(": error: ").count(), 1, "{report}");
}

#[test]
fn a_name_in_a_package_file_and_a_test_file_is_declared_twice() {
    // A test file's names share the package's table, so the clash is the usual error,
    // at the test file's name, wherever tests are loaded; `Skip` never reads the file.
    let files = [
        ("daemon.afk", "import \"shared\"\n"),
        ("shared/commits.afk", "helper :: proc() {\n}\n"),
        (
            "shared/commits_test.afk",
            "helper :: proc() {\n}\n\ntest \"t\" {\n  helper()\n}\n",
        ),
    ];
    let dir = config_dir(&files);
    let (report, ran) = typecheck_tests(dir.path(), Tests::Check);
    assert!(
        report.contains(
            "shared/commits_test.afk:1:1: error: \"helper\" is declared twice in package shared\n"
        ),
        "{report}"
    );
    assert_eq!(report.matches(": error: ").count(), 1, "{report}");
    assert_eq!(ran, Vec::<String>::new());
    let (report, _) = typecheck_tests(dir.path(), Tests::Skip);
    assert_eq!(report, "");
}

#[test]
fn two_tests_of_one_name_name_both_places() {
    let dir = config_dir(&[
        (
            "daemon.afk",
            "import \"shared\"\n\ntest \"same\" {\n}\n\ntest \"same\" {\n}\n",
        ),
        ("shared/commits.afk", "test \"dup\" {\n}\n"),
        (
            "shared/commits_test.afk",
            "test \"other\" {\n}\n\ntest \"dup\" {\n}\n",
        ),
    ]);
    let (report, _) = typecheck_tests(dir.path(), Tests::Check);
    let one_file = "daemon.afk:6:6: error: two tests of package main are named \"same\"\n\
        test \"same\" {\n     ^^^^^^\n  note: the first is here (daemon.afk:3)\n  hint: rename one of them\n";
    let across = "shared/commits_test.afk:4:6: error: two tests of package shared are named \"dup\"\n\
        test \"dup\" {\n     ^^^^^\n  note: the first is here (shared/commits.afk:1)\n  hint: rename one of them\n";
    assert_eq!(report, format!("{one_file}{across}"));
}

#[test]
fn a_test_that_reaches_what_a_constant_may_not_call_is_the_loads_error() {
    // `sh`, a `$` line, a proc that reaches `exec`, a `with` and an agent each give the words a
    // proc called at load gets, at the call and naming the test, and no test runs.
    let src = r#"import "afkd"; import "ai:claude"; import "std:env"; import "std:io"

builder :: agent(claude) {
}

stage :: proc() {
  _ = exec([ "make" ])
}

test "shells out" {
  _ = sh("git log")
}

test "a line" {
  $ echo 日本
}

test "through a proc" {
  stage()
}

test "within a scope" {
  with env.vars({ A: "1" }) {
    io.println("x")
  }
}

test "asks an agent" {
  _ = ask builder("review it")
}

test "computes" {
  _ = len("日本")
}
"#;
    let dir = config_dir(&[("daemon.afk", src)]);
    let (report, ran) = typecheck_tests(dir.path(), Tests::Run(&[]));
    let at = |needle: &str| {
        let line = line_of(src, needle);
        let column = src.lines().nth(line - 1).unwrap().find(needle).unwrap() + 1;
        format!("daemon.afk:{line}:{column}: error: ")
    };
    let hint = "hint: a proc called at load computes from its arguments, constants and the std functions that run at load; run";
    for (needle, test, what) in [
        ("sh(\"git log\")", "shells out", "sh"),
        ("$ echo 日本", "a line", "a `$` command"),
        ("stage()", "through a proc", "exec"),
        ("with env.vars", "within a scope", "a `with`"),
        (
            "builder(\"review it\")",
            "asks an agent",
            "agent \"builder\"",
        ),
    ] {
        let heading = format!(
            "{}test \"{test}\" cannot run at load: it reaches {what} at daemon.afk:",
            at(needle)
        );
        assert!(report.contains(&heading), "{heading}\n{report}");
    }
    assert!(report.contains(hint), "{report}");
    assert_eq!(report.matches(": error: ").count(), 5, "{report}");
    assert_eq!(
        ran,
        Vec::<String>::new(),
        "a load with an error runs nothing"
    );
}

#[test]
fn a_test_is_checked_as_a_procs_body_is() {
    let dir = config_dir(&[(
        "daemon.afk",
        "double :: proc(n: int) -> int {\n  return n * 2\n}\n\ntest \"wrong\" {\n  _ = double(\"two\")\n  return 3\n}\n",
    )]);
    let (report, _) = typecheck_tests(dir.path(), Tests::Check);
    assert!(
        report.contains("error: expected int, found str"),
        "{report}"
    );
    assert!(
        report.contains("error: a test returns no value"),
        "{report}"
    );
}

#[test]
fn a_test_using_a_generic_proc_builds_no_instance_and_a_trees_ir_is_the_same() {
    let daemon = "import \"afkd\"; import \"svc:manual\"\n\nfirst[T] :: proc(xs: list[T]) -> T {\n  return xs[0] ?? fail(\"no item\")\n}\n\nhello :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo 日本\n  }\n}\n\ntest \"first\" {\n  _ = first[int]([ 1, 2 ])\n}\n";
    let dir = config_dir(&[
        ("daemon.afk", daemon),
        (
            "daemon_test.afk",
            "twice :: proc() -> str {\n  return first[str]([ \"日本\" ])\n}\n\ntest \"twice\" {\n  _ = twice()\n}\n",
        ),
    ]);
    let skipped = build_ir_tests(dir.path(), Tests::Skip).expect("the tree builds");
    let checked = build_ir_tests(dir.path(), Tests::Check).expect("the tree builds with tests");
    assert_eq!(skipped, checked);
    let procs: Vec<&str> = checked
        .procs
        .iter()
        .map(|p| p.origin.identity.as_str())
        .collect();
    assert!(
        !procs.iter().any(|name| name.starts_with("first[")),
        "{procs:?}"
    );
}

#[test]
fn a_run_gives_pass_and_fail_with_the_innermost_statements_file_and_line() {
    let dir = tree();
    let (report, ran) = typecheck_tests(dir.path(), Tests::Run(&[]));
    assert_eq!(report, "");
    let in_test = |needle: &str| line_of(COMMITS_TEST, needle);
    let in_commits = |needle: &str| line_of(COMMITS, needle);
    assert_eq!(
        ran,
        [
            "main main passes: ok".to_owned(),
            format!(
                "main main fails inside a proc: FAIL not a conventional commit: no colon here — 日本 (shared/commits.afk:{})",
                in_commits("fail(\"not a conventional commit")
            ),
            "shared accepts a subject of the limit's length: ok".to_owned(),
            "shared accepts a multi-line message: ok".to_owned(),
            "shared rejects a full stop: ok".to_owned(),
            "shared rejects an empty message: ok".to_owned(),
            format!(
                "shared fails on purpose: FAIL this one fails — 日本 (shared/commits_test.afk:{})",
                in_test("fail(\"this one fails")
            ),
            format!(
                "shared divides by zero: FAIL division by zero (shared/commits_test.afk:{})",
                in_test("_ = 1 / zero")
            ),
            format!(
                "shared loops past the steps: FAIL ran past the load's 1000000 steps (shared/commits_test.afk:{})",
                in_test("n = n + i")
            ),
            "shared passes after the loop: ok".to_owned(),
        ]
    );
}

#[test]
fn names_select_the_tests_whose_name_holds_one_of_them() {
    let dir = tree();
    let (_, ran) = typecheck_tests(dir.path(), Tests::Run(&["full stop".to_owned()]));
    assert_eq!(ran, ["shared rejects a full stop: ok"]);
    let names = ["日本".to_owned(), "empty".to_owned()];
    let (_, ran) = typecheck_tests(dir.path(), Tests::Run(&names));
    assert_eq!(ran, ["shared rejects an empty message: ok"]);
    let (_, ran) = typecheck_tests(dir.path(), Tests::Run(&["no such test".to_owned()]));
    assert_eq!(ran, Vec::<String>::new());
}

#[test]
fn a_pattern_if_runs_in_a_test_and_in_a_constant_at_load() {
    // A constant whose proc tests a pattern, on `Err`, `Ok` and an enum member, is computed at
    // load, and a test block runs pattern `if`s on locals: each binds its names in
    // its block and takes the `else` when its pattern does not take the value.
    let src = r#"import "afkd"; import "std:int"; import "svc:manual"

Step :: enum { Passed, Failed(str, int) }

parse :: proc(text: str) -> result[int, str] {
  if text == "" {
    return Err("empty — 日本")
  }
  Ok(7)
}

describe :: proc(text: str) -> str {
  if Err(e) := parse(text) {
    return "err: #{e}"
  }
  if Ok(n) := parse(text) { "ok #{int.to_str(n)}" } else { "no" }
}

code_of :: proc(step: Step) -> int {
  if Failed(_, code) := step {
    return code
  }
  0
}

DESCRIBED :: describe("")
CODE :: code_of(Failed("赤", 4))
NONE :: code_of(Passed)

hello :: service(manual) {
  on_run proc(_run: afkd.Run) {
    $ echo #{DESCRIBED} #{int.to_str(CODE)} #{int.to_str(NONE)}
  }
}

test "a constant reads its err and its member" {
  if DESCRIBED != "err: empty — 日本" || CODE != 4 || NONE != 0 {
    fail("got #{DESCRIBED} #{int.to_str(CODE)} #{int.to_str(NONE)}")
  }
}

test "an ok takes its block and an err its else" {
  if Ok(n) := parse("x") {
    if n != 7 {
      fail("n is #{int.to_str(n)}")
    }
  } else {
    fail("an Ok skipped its block")
  }
  if Ok(_) := parse("") {
    fail("an Err took an Ok pattern")
  } else if Err(e) := parse("") {
    if e != "empty — 日本" {
      fail("e is #{e}")
    }
  } else {
    fail("an Err skipped its pattern")
  }
}

test "a member with places binds each" {
  failed: Step = Failed("赤", 4)
  passed: Step = Passed
  if Failed(why, code) := failed {
    if why != "赤" || code != 4 {
      fail("got #{why} #{int.to_str(code)}")
    }
  }
  if Failed(_, _) := passed {
    fail("Passed took Failed")
  }
}
"#;
    let dir = config_dir(&[("daemon.afk", src)]);
    let (report, ran) = typecheck_tests(dir.path(), Tests::Run(&[]));
    assert_eq!(report, "");
    assert_eq!(
        ran,
        [
            "main a constant reads its err and its member: ok",
            "main an ok takes its block and an err its else: ok",
            "main a member with places binds each: ok",
        ]
    );
}
