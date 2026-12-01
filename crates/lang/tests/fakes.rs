//! `std:test` and `test.fake_sh` (reference §14.28, §19.3, §19.6): a test that fakes `sh`,
//! `exec` and `$` lines, what its fakes answer, and what a faked test may still not reach.

use afkd_lang::Tests;

use crate::support::{config_dir, typecheck_tests};

/// The line of the first `needle` in `src`, from 1.
fn line_of(src: &str, needle: &str) -> usize {
    let at = src.find(needle).expect("the needle is in the source");
    src[..at].matches('\n').count() + 1
}

/// `src` as a one-file config, checked with the tests loaded: its report.
fn check(src: &str) -> String {
    let dir = config_dir(&[("daemon.afk", src)]);
    typecheck_tests(dir.path(), Tests::Check).0
}

/// `src` as a one-file config, its tests run: the report and each test's outcome.
fn run(src: &str) -> (String, Vec<String>) {
    let dir = config_dir(&[("daemon.afk", src)]);
    typecheck_tests(dir.path(), Tests::Run(&[]))
}

#[test]
fn a_test_call_outside_a_test_block_is_the_one_error() {
    let src = r#"import "std:test"

go :: proc() {
  test.fake_sh("git *", Ok("日本"))
}

piped :: proc() {
  "git *" |> test.fake_sh(Ok(""))
}

LIMIT :: test.fake_sh("git *", Ok(""))

local :: proc() {
  INNER :: test.fake_sh("git *", Ok(""))
}
"#;
    let report = check(src);
    let hint = "  hint: call it in a test block\n";
    for line in [4, 8, 11, 14] {
        let heading = format!("daemon.afk:{line}:");
        assert!(report.contains(&heading), "{heading}\n{report}");
    }
    assert_eq!(
        report
            .matches("error: test.fake_sh is only for tests\n")
            .count(),
        4,
        "{report}"
    );
    assert_eq!(report.matches(hint).count(), 4, "{report}");
    assert_eq!(report.matches(": error: ").count(), 4, "{report}");
    assert!(!report.contains("cannot run at load"), "{report}");
}

#[test]
fn a_test_call_in_a_test_files_proc_is_only_for_tests() {
    let files = [
        ("daemon.afk", "import \"shared\"\n"),
        ("shared/commits.afk", "fine :: proc() {\n}\n"),
        (
            "shared/commits_test.afk",
            "import \"std:test\"\n\nhelper :: proc() {\n  test.fake_sh(\"git *\", Ok(\"\"))\n}\n\ntest \"t\" {\n  helper()\n}\n",
        ),
    ];
    let dir = config_dir(&files);
    let (report, ran) = typecheck_tests(dir.path(), Tests::Check);
    assert!(
        report.contains(
            "shared/commits_test.afk:4:3: error: test.fake_sh is only for tests\n  test.fake_sh(\"git *\", Ok(\"\"))\n  ^^^^^^^^^^^^\n  hint: call it in a test block\n"
        ),
        "{report}"
    );
    assert_eq!(report.matches(": error: ").count(), 1, "{report}");
    assert_eq!(ran, Vec::<String>::new());
}

/// The answers a fake gives, as a test writes them.
#[test]
fn an_answer_is_an_ok_of_text_or_an_err_of_an_error_literal() {
    let src = r#"import "std:test"

test "answers" {
  test.fake_sh("git *", Ok("日本"))
  test.fake_sh("make *", Err({ code: 2, message: "no rule — 日本" }))
  test.fake_sh("ls *", Err({ code: 2, stdout: "a", stderr: "b" }))
  test.fake_sh("true", Err({}))
  test.fake_sh("pwd", Ok(""))
}
"#;
    assert_eq!(check(src), "");
}

#[test]
fn a_wrong_answer_is_a_type_error() {
    let cases = [
        (
            "Err({ cod: 2 })",
            "error: afkd.Process_Error has no field \"cod\"\n",
            "hint: did you mean \"code\"?",
        ),
        (
            "Err({ duration: 1s })",
            "error: afkd.Process_Error has no field \"duration\"\n",
            "hint: its fields are code, message, stdout and stderr",
        ),
        (
            "Err({ code: \"2\" })",
            "error: expected int, found str\n",
            "",
        ),
        (
            "Err({ message: 2 })",
            "error: expected str, found int\n",
            "",
        ),
        ("Ok(3)", "error: expected str, found int\n", ""),
        (
            "Err(\"boom\")",
            "error: expected afkd.Process_Error, found str\n",
            "",
        ),
    ];
    for (answer, said, hint) in cases {
        let src = format!(
            "import \"std:test\"\n\ntest \"t\" {{\n  test.fake_sh(\"git *\", {answer})\n}}\n"
        );
        let report = check(&src);
        assert!(report.contains(said), "{answer}:\n{report}");
        assert!(report.contains(hint), "{answer}:\n{report}");
        assert_eq!(
            report.matches(": error: ").count(),
            1,
            "{answer}:\n{report}"
        );
    }
}

#[test]
fn test_needs_its_import_like_every_package() {
    let report = check("test \"t\" {\n  test.fake_sh(\"git *\", Ok(\"\"))\n}\n");
    assert!(
        report.contains("error: test is not imported in this file"),
        "{report}"
    );
    assert!(report.contains("hint: add import \"std:test\""), "{report}");
    assert_eq!(report.matches(": error: ").count(), 1, "{report}");
}

#[test]
fn a_brace_literal_is_a_map_anywhere_but_a_fakes_err() {
    // Outside the answer of `test.fake_sh`, `Err({ … })` is no `afkd.Process_Error`: a map
    // where an error is expected is a type error as it always was.
    let src = r"fail_with :: proc() -> result[str, afkd.Process_Error] {
  return Err({ code: 2 })
}
";
    let report = check(&format!("import \"afkd\"\n\n{src}"));
    assert!(
        report.contains("error: expected afkd.Process_Error, found map[str, int]"),
        "{report}"
    );
}

/// A config with the procs a faked test reaches `sh`, `exec` and a `$` line through.
const PROCS: &str = r#"import "std:test"
import "std:int"
import "std:duration"

log_line :: proc() -> str {
  r := sh("git log --oneline main")
  if Ok(out) := r {
    return out.stdout
  }
  if Err(e) := r {
    return "failed #{int.to_str(e.code)}|#{e.message}|#{e.stdout}|#{e.stderr}|#{duration.to_str(e.duration)}"
  }
  ""
}

touch_marker :: proc(path: str) {
  _ = exec([ "touch", path ])
  $ touch #{path}
}

sync :: proc() -> str {
  touch_marker("marker")
  return log_line()
}
"#;

/// `PROCS` and `tests`, as one source.
fn with_tests(tests: &str) -> String {
    format!("{PROCS}\n{tests}")
}

#[test]
fn a_faked_test_loads_and_passes_through_a_chain_of_procs() {
    let src = with_tests(
        r#"test "a chain of procs is answered" {
  test.fake_sh("git log *", Ok("abc 日本\n"))
  test.fake_sh("touch *", Ok(""))
  out := sync()
  if out != "abc 日本\n" {
    fail("got #{out}")
  }
}

test "the last fake set answers" {
  test.fake_sh("git *", Ok("first"))
  test.fake_sh("git log *", Ok("second"))
  a := log_line()
  test.fake_sh("git *", Err({ code: 2, message: "boom" }))
  b := log_line()
  if a != "second" || b != "failed 2|boom|||0ms" {
    fail("got #{a} and #{b}")
  }
}

test "an err's fields default" {
  test.fake_sh("git *", Err({}))
  a := log_line()
  test.fake_sh("git *", Err({ code: 127 }))
  b := log_line()
  test.fake_sh("git *", Err({ code: 3, stdout: "out", stderr: "err — 日本" }))
  c := log_line()
  if a != "failed 1|exit status 1|||0ms" || b != "failed 127|exit status 127|||0ms" {
    fail("got #{a} and #{b}")
  }
  if c != "failed 3|exit status 3|out|err — 日本|0ms" {
    fail("got #{c}")
  }
}

test "a star takes slashes and spaces and the whole command must match" {
  test.fake_sh("git * main", Ok("whole"))
  test.fake_sh("git log", Ok("short"))
  test.fake_sh("touch *", Ok(""))
  touch_marker("日本/a b")
  a := log_line()
  if a != "whole" {
    fail("got #{a}")
  }
}

test "exec matches its argv joined by spaces and a line by its quoted text" {
  test.fake_sh("touch 日本/a b", Ok(""))
  _ = exec([ "touch", "日本/a b" ])
  test.fake_sh("touch '日本/a b'", Ok(""))
  name := "日本/a b"
  $ touch #{name}
}

test "a sh in the body, and a line in the body, are answered" {
  test.fake_sh("echo *", Ok("hi"))
  r := sh("echo hi")
  $ echo 'a b'
  if Ok(out) := r {
    if out.stdout != "hi" || out.stderr != "" {
      fail("got #{out.stdout}")
    }
  }
}
"#,
    );
    let (report, ran) = run(&src);
    assert_eq!(report, "");
    assert_eq!(
        ran,
        [
            "main a chain of procs is answered: ok",
            "main the last fake set answers: ok",
            "main an err's fields default: ok",
            "main a star takes slashes and spaces and the whole command must match: ok",
            "main exec matches its argv joined by spaces and a line by its quoted text: ok",
            "main a sh in the body, and a line in the body, are answered: ok",
        ]
    );
}

#[test]
fn the_same_test_without_its_fake_keeps_the_load_error() {
    let src = with_tests(
        r#"test "unfaked" {
  _ = sync()
}
"#,
    );
    let report = check(&src);
    let line = line_of(&src, "exec([ \"touch\"");
    let said = format!(
        "error: test \"unfaked\" cannot run at load: it reaches exec at daemon.afk:{line}, through sync -> touch_marker\n"
    );
    assert!(report.contains(&said), "{said}\n{report}");
    assert_eq!(report.matches(": error: ").count(), 1, "{report}");
}

#[test]
fn a_faked_test_that_also_reaches_an_agent_or_a_with_still_errors() {
    let src = r#"import "afkd"; import "ai:claude"; import "std:env"; import "std:test"

builder :: agent(claude) {
}

scoped :: proc() {
  with env.vars({ A: "1" }) {
    $ echo 日本
  }
}

test "asks an agent" {
  test.fake_sh("*", Ok(""))
  _ = ask builder("review it")
}

test "within a scope" {
  test.fake_sh("*", Ok(""))
  with env.vars({ A: "1" }) {
    $ echo 日本
  }
}

test "through a proc" {
  test.fake_sh("*", Ok(""))
  scoped()
}
"#;
    let report = check(src);
    for (test, what) in [
        ("asks an agent", "agent \"builder\""),
        ("within a scope", "a `with`"),
        ("through a proc", "a `with`"),
    ] {
        let said =
            format!("error: test \"{test}\" cannot run at load: it reaches {what} at daemon.afk:");
        assert!(report.contains(&said), "{said}\n{report}");
    }
    let with_line = line_of(src, "with env.vars({ A: \"1\" }) {");
    assert!(
        report.contains(&format!(
            "through a proc\" cannot run at load: it reaches a `with` at daemon.afk:{with_line}\n"
        )),
        "{report}"
    );
    assert_eq!(report.matches(": error: ").count(), 3, "{report}");
}

#[test]
fn a_test_run_fails_at_the_line_of_a_command_no_fake_answers() {
    let src = with_tests(
        r#"test "before any fake" {
  _ = log_line()
  test.fake_sh("git *", Ok(""))
}

test "nothing matches" {
  test.fake_sh("make *", Ok(""))
  _ = log_line()
}

test "a line nothing answers" {
  test.fake_sh("touch marker", Ok(""))
  touch_marker("marker")
}

test "an unmatched exec" {
  test.fake_sh("touch", Ok(""))
  touch_marker("marker")
}
"#,
    );
    let (report, ran) = run(&src);
    assert_eq!(report, "");
    let sh_line = line_of(&src, "r := sh(");
    let exec_line = line_of(&src, "_ = exec([ \"touch\"");
    let line_line = line_of(&src, "$ touch #{path}");
    assert_eq!(
        ran,
        [
            format!("main before any fake: FAIL no test.fake_sh answers git log --oneline main (daemon.afk:{sh_line})"),
            format!("main nothing matches: FAIL no test.fake_sh answers git log --oneline main (daemon.afk:{sh_line})"),
            format!("main a line nothing answers: FAIL no test.fake_sh answers touch 'marker' (daemon.afk:{line_line})"),
            format!("main an unmatched exec: FAIL no test.fake_sh answers touch marker (daemon.afk:{exec_line})"),
        ]
    );
}

#[test]
fn a_dollar_statement_that_gets_an_err_fails_with_the_runs_own_words() {
    let src = with_tests(
        r##"test "an err on a line" {
  test.fake_sh("touch *", Err({ code: 3 }))
  $ touch marker
}

test "a quoted value and a message of its own" {
  test.fake_sh("echo *", Err({ message: "disk 日本 full" }))
  name := "it's"
  $ echo #{name} "#{name}" '#{name}'
}

test "a fake is gone when its test ends" {
  test.fake_sh("other", Ok(""))
  $ echo 1
}

test "an err as a value is read, not failed" {
  test.fake_sh("echo *", Err({ code: 9 }))
  r := $ echo 1
  if Err(e) := r {
    if e.code != 9 {
      fail("code #{int.to_str(e.code)}")
    }
  }
}
"##,
    );
    let (report, ran) = run(&src);
    assert_eq!(report, "");
    let at = |needle: &str| line_of(&src, needle);
    assert_eq!(
        ran,
        [
            format!(
                "main an err on a line: FAIL command failed: touch marker (exit status 3) (daemon.afk:{})",
                at("$ touch marker")
            ),
            format!(
                "main a quoted value and a message of its own: FAIL command failed: echo 'it'\\''s' \"it's\" 'it'\\''s' (disk 日本 full) (daemon.afk:{})",
                at("$ echo #{name}")
            ),
            format!(
                "main a fake is gone when its test ends: FAIL no test.fake_sh answers echo 1 (daemon.afk:{})",
                at("$ echo 1\n}\n\ntest \"an err as a value")
            ),
            "main an err as a value is read, not failed: ok".to_owned(),
        ]
    );
}
