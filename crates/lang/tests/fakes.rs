//! `std:test`, `test.fake_sh` and `test.fake_http` (reference §14.28, §19.3, §19.6): a test
//! that fakes `sh`, `exec` and `$` lines and the network, what its fakes answer, and what a
//! faked test may still not reach.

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

/// The answers `test.fake_http` gives, as a test writes them.
#[test]
fn an_http_answer_is_an_ok_response_or_an_err_message() {
    let src = r#"import "std:test"

test "answers" {
  test.fake_http("https://api.example.com/*", Ok({ status: 200, body: "v2 日本" }))
  test.fake_http("https://api.example.com/h", Ok({ status: 404, body: "", headers: { etag: "x" } }))
  test.fake_http("https://down.example.com/*", Err({ message: "refused — 日本" }))
  test.fake_http("*", Ok({ body: "reordered", status: 201, headers: { } }))
}
"#;
    assert_eq!(check(src), "");
}

#[test]
fn a_wrong_http_answer_is_a_type_error() {
    let cases = [
        (
            "Ok({ status: \"200\", body: \"\" })",
            "error: expected int, found str\n",
            "",
            1,
        ),
        (
            "Ok({ status: 200, body: 1 })",
            "error: expected str, found int\n",
            "",
            1,
        ),
        (
            "Ok({ status: 200, body: \"\", headers: { a: 1 } })",
            "error: expected str, found int\n",
            "hint: write \"1\"",
            1,
        ),
        (
            "Err({ message: 2 })",
            "error: expected str, found int\n",
            "",
            1,
        ),
        (
            "Ok({ stat: 200, body: \"\" })",
            "error: net.Http_Response has no field \"stat\"\n",
            "hint: did you mean \"status\"?",
            1,
        ),
        (
            "Ok({ status: 200, body: \"\", zzz: 1 })",
            "error: net.Http_Response has no field \"zzz\"\n",
            "hint: its fields are status, headers and body",
            1,
        ),
        (
            "Err({ code: 1 })",
            "error: net.Http_Error has no field \"code\"\n",
            "hint: its fields are message",
            2,
        ),
        (
            "Err({ mesage: \"x\" })",
            "error: net.Http_Error has no field \"mesage\"\n",
            "hint: did you mean \"message\"?",
            1,
        ),
        (
            "Ok({ body: \"\" })",
            "error: net.Http_Response is missing field \"status\"\n",
            "hint: add status: … to the literal",
            1,
        ),
        (
            "Ok({ status: 200 })",
            "error: net.Http_Response is missing field \"body\"\n",
            "hint: add body: … to the literal",
            1,
        ),
        (
            "Ok({ })",
            "error: net.Http_Response is missing fields \"status\" and \"body\"\n",
            "hint: add status: …, body: … to the literal",
            1,
        ),
        (
            "Err({ })",
            "error: net.Http_Error is missing field \"message\"\n",
            "hint: add message: … to the literal",
            1,
        ),
        (
            "Ok(\"text\")",
            "error: expected net.Http_Response, found str\n",
            "",
            1,
        ),
        (
            "Err(\"boom\")",
            "error: expected net.Http_Error, found str\n",
            "",
            1,
        ),
    ];
    for (answer, said, hint, errors) in cases {
        let src = format!(
            "import \"std:test\"\n\ntest \"t\" {{\n  test.fake_http(\"https://a.test/*\", {answer})\n}}\n"
        );
        let report = check(&src);
        assert!(report.contains(said), "{answer}:\n{report}");
        assert!(report.contains(hint), "{answer}:\n{report}");
        assert_eq!(
            report.matches(": error: ").count(),
            errors,
            "{answer}:\n{report}"
        );
    }
}

#[test]
fn a_brace_literal_is_a_map_anywhere_but_a_fake_https_answer() {
    let src = r#"import "std:net"

refused :: proc() -> result[net.Http_Response, net.Http_Error] {
  return Err({ message: "x" })
}
"#;
    let report = check(src);
    assert!(
        report.contains("error: expected net.Http_Error, found map[str, str]"),
        "{report}"
    );
    // A `test.fake_sh` answer is no response: its `Ok` takes text.
    let report = check(
        "import \"std:test\"\n\ntest \"t\" {\n  test.fake_sh(\"*\", Ok({ status: 200, body: \"\" }))\n}\n",
    );
    assert!(
        report.contains("error: expected str, found map["),
        "{report}"
    );
}

#[test]
fn test_fake_http_outside_a_test_block_is_the_one_error() {
    let src = r#"import "std:test"

go :: proc() {
  test.fake_http("https://a.test/*", Ok({ status: 200, body: "日本" }))
}

piped :: proc() {
  "https://a.test/*" |> test.fake_http(Ok({ status: 200, body: "" }))
}

LIMIT :: test.fake_http("https://a.test/*", Err({ message: "x" }))
"#;
    let report = check(src);
    assert_eq!(
        report
            .matches("error: test.fake_http is only for tests\n")
            .count(),
        3,
        "{report}"
    );
    assert_eq!(
        report.matches("  hint: call it in a test block\n").count(),
        3,
        "{report}"
    );
    assert_eq!(report.matches(": error: ").count(), 3, "{report}");
    assert!(!report.contains("cannot run at load"), "{report}");
}

/// A config with the procs a faked test reaches `net.http_get`, `net.http_post` and
/// `net.http_request` through: each is read by a `match`, and `collect` calls them in turn.
const NET_PROCS: &str = r##"import "std:test"
import "std:net"
import "std:int"

page :: proc(url: str) -> str {
  match net.http_get(url) {
    Ok(r) => return "#{int.to_str(r.status)} #{r.body} #{int.to_str(len(r.headers))}"
    Err(e) => return "err #{e.message}"
  }
}

send :: proc(url: str) -> str {
  match net.http_post(url, "{\"n\": 1}", headers={ X: "1" }, timeout=5s) {
    Ok(r) => return "#{int.to_str(r.status)} #{r.body} #{int.to_str(len(r.headers))}"
    Err(e) => return "err #{e.message}"
  }
}

call :: proc(method: str, url: str) -> str {
  match net.http_request(method, url, body="b") {
    Ok(r) => return "#{int.to_str(r.status)} #{r.body} #{int.to_str(len(r.headers))}"
    Err(e) => return "err #{e.message}"
  }
}

collect :: proc(base: str) -> str {
  a := page("#{base}/a")
  b := send("#{base}/b")
  c := call("PURGE", "#{base}/c")
  return "#{a}|#{b}|#{c}"
}
"##;

/// `NET_PROCS` and `tests`, as one source.
fn with_net_tests(tests: &str) -> String {
    format!("{NET_PROCS}\n{tests}")
}

#[test]
fn a_faked_test_loads_and_passes_through_net_calls_in_a_chain_of_procs() {
    let src = with_net_tests(
        r#"test "a chain of procs is answered, whatever the method" {
  test.fake_http("https://api.example.com/*", Ok({ status: 200, body: "v2 日本" }))
  out := collect("https://api.example.com")
  if out != "200 v2 日本 0|200 v2 日本 0|200 v2 日本 0" {
    fail("got #{out}")
  }
}

test "the last fake set answers, by the whole URL" {
  test.fake_http("https://api.example.com/*", Ok({ status: 200, body: "first" }))
  test.fake_http("https://api.example.com/b", Ok({ status: 201, body: "日本", headers: { etag: "x" } }))
  a := page("https://api.example.com/a")
  b := send("https://api.example.com/b")
  c := call("DELETE", "https://api.example.com/b")
  d := page("https://api.example.com/b")
  test.fake_http("*", Ok({ status: 202, body: "all" }))
  e := page("https://api.example.com/b")
  if a != "200 first 0" || b != "201 日本 1" || c != b || d != b || e != "202 all 0" {
    fail("got #{a} #{b} #{c} #{d} #{e}")
  }
}

test "an err answer is read by a match" {
  test.fake_http("https://down.example.com/*", Err({ message: "refused — 日本" }))
  test.fake_http("https://api.example.com/*", Ok({ status: 500, body: "" }))
  a := page("https://down.example.com/a")
  b := send("https://down.example.com/b")
  c := call("GET", "https://down.example.com/c")
  d := page("https://api.example.com/a")
  if a != "err refused — 日本" || b != a || c != a || d != "500  0" {
    fail("got #{a} #{b} #{c} #{d}")
  }
}

test "a call in the body is answered, a star takes slashes and the URL is matched whole" {
  test.fake_http("https://x.test/*/v?", Ok({ status: 200, body: "q" }))
  test.fake_http("https://x.test/*/v", Ok({ status: 200, body: "plain" }))
  r := net.http_get("https://x.test/a/b c/v")
  if Ok(resp) := r {
    if resp.body != "plain" {
      fail("got #{resp.body}")
    }
  }
}

test "a sh fake alone answers no URL" {
  test.fake_sh("*", Ok(""))
  out := collect("https://api.example.com")
  fail("got #{out}")
}
"#,
    );
    let (report, ran) = run(&src);
    assert_eq!(report, "");
    let get_line = line_of(&src, "match net.http_get(url)");
    assert_eq!(
        ran,
        [
            "main a chain of procs is answered, whatever the method: ok".to_owned(),
            "main the last fake set answers, by the whole URL: ok".to_owned(),
            "main an err answer is read by a match: ok".to_owned(),
            "main a call in the body is answered, a star takes slashes and the URL is matched whole: ok".to_owned(),
            format!("main a sh fake alone answers no URL: FAIL no test.fake_http answers https://api.example.com/a (daemon.afk:{get_line})"),
        ]
    );
}

#[test]
fn the_same_net_tests_without_their_fake_keep_the_load_error() {
    let src = with_net_tests(
        r#"test "unfaked get" {
  _ = collect("https://api.example.com")
}

test "unfaked post" {
  _ = send("https://api.example.com/b")
}

test "unfaked request" {
  _ = call("GET", "https://api.example.com/c")
}

test "unfaked in the body" {
  _ = net.http_get("https://api.example.com/a")
}
"#,
    );
    let report = check(&src);
    let at = |needle: &str| line_of(&src, needle);
    for (test, what, line, through) in [
        (
            "unfaked get",
            "net.http_get",
            at("net.http_get(url)"),
            ", through collect -> page",
        ),
        ("unfaked post", "net.http_post", at("net.http_post(url"), ""),
        (
            "unfaked request",
            "net.http_request",
            at("net.http_request(method"),
            "",
        ),
        (
            "unfaked in the body",
            "net.http_get",
            at("_ = net.http_get("),
            "",
        ),
    ] {
        let said = format!(
            "error: test \"{test}\" cannot run at load: it reaches {what} at daemon.afk:{line}{through}\n"
        );
        assert!(report.contains(&said), "{said}\n{report}");
    }
    assert_eq!(report.matches(": error: ").count(), 4, "{report}");
}

#[test]
fn a_net_call_no_fake_matches_fails_the_test_at_its_line() {
    let src = with_net_tests(
        r#"test "nothing matches" {
  test.fake_http("https://api.example.com/*", Ok({ status: 200, body: "" }))
  _ = page("https://other.example.com/a?q=日本")
}

test "a post nothing matches" {
  test.fake_http("https://api.example.com/b", Ok({ status: 200, body: "" }))
  _ = send("https://api.example.com/b/")
}

test "a request nothing matches" {
  test.fake_http("*/a", Ok({ status: 200, body: "" }))
  _ = call("PURGE", "https://api.example.com/c")
}

test "before any fake" {
  _ = page("https://api.example.com/a")
  test.fake_http("*", Ok({ status: 200, body: "" }))
}
"#,
    );
    let (report, ran) = run(&src);
    assert_eq!(report, "");
    let at = |needle: &str| line_of(&src, needle);
    let (get, post, request) = (
        at("match net.http_get(url)"),
        at("match net.http_post(url"),
        at("match net.http_request(method"),
    );
    assert_eq!(
        ran,
        [
            format!("main nothing matches: FAIL no test.fake_http answers https://other.example.com/a?q=日本 (daemon.afk:{get})"),
            format!("main a post nothing matches: FAIL no test.fake_http answers https://api.example.com/b/ (daemon.afk:{post})"),
            format!("main a request nothing matches: FAIL no test.fake_http answers https://api.example.com/c (daemon.afk:{request})"),
            format!("main before any fake: FAIL no test.fake_http answers https://api.example.com/a (daemon.afk:{get})"),
        ]
    );
}

/// A config with the procs a faked test reaches `fs` and `path` calls through: `report` calls
/// `save`, which makes a directory and writes into it, and reads what it wrote back.
const FS_PROCS: &str = r##"import "std:fs"
import "std:int"
import "std:path"
import "std:str"
import "std:test"

DIR :: "notes/日本"

save :: proc(name: str, text: str) {
  _ = fs.make_dir(DIR, parents=true)
  _ = fs.write_file("#{DIR}/#{name}", text)
}

size_of :: proc(p: str) -> int {
  match fs.stat(p) {
    Ok(s) => return s.size
    Err(_) => return -1
  }
}

ls :: proc(p: str) -> str {
  match fs.list_dir(p) {
    Ok(names) => return str.join(names, ",")
    Err(e) => return "err #{e.message}"
  }
}

found :: proc(pattern: str) -> str {
  match fs.glob(pattern) {
    Ok(paths) => return str.join(paths, ",")
    Err(e) => return "err #{e.message}"
  }
}

slurp :: proc(p: str) -> str {
  match fs.read_file(p) {
    Ok(text) => return text
    Err(e) => return "err #{e.message} at #{e.path}"
  }
}

report :: proc() -> str {
  save("a.md", "héllo")
  save("empty.md", "")
  _ = fs.append_file("#{DIR}/a.md", "!")
  body := slurp("#{DIR}/a.md")
  motd := slurp("etc/motd")
  big := int.to_str(size_of("#{DIR}/a.md"))
  none := int.to_str(size_of("#{DIR}/empty.md"))
  home := path.home() ?? "no home"
  return "#{body}|#{motd}|#{big}|#{none}|#{ls(DIR)}|#{found("notes/*/*.md")}|#{path.abs("x")}|#{home}"
}
"##;

/// `FS_PROCS` and `tests`, as one source.
fn with_fs_tests(tests: &str) -> String {
    format!("{FS_PROCS}\n{tests}")
}

#[test]
fn a_faked_test_loads_and_passes_through_fs_and_path_calls_in_a_chain_of_procs() {
    let src = with_fs_tests(
        r##"test "a chain of procs writes and reads the tree" {
  test.fake_fs({ "/etc/motd": "hi 日本" })
  out := report()
  want := "héllo!|hi 日本|7|0|a.md,empty.md|notes/日本/a.md,notes/日本/empty.md|/x|/home/test"
  if out != want {
    fail("got #{out}")
  }
}

test "the files are written into the tree by name, and the paths are read from /" {
  test.fake_fs({ "b/2.txt": "b", "/a/1.txt": "a", "c": "" })
  out := "#{ls("/")}|#{ls("a")}|#{ls("/b")}|#{slurp("/c")}|#{found("**/*.txt")}"
  if out != "a,b,c,home|1.txt|2.txt||a/1.txt,b/2.txt" {
    fail("got #{out}")
  }
}

test "a test with no fs fake but an sh fake has the empty tree" {
  test.fake_sh("*", Ok(""))
  out := "#{ls("/")}|#{ls("/home")}|#{ls("/home/test")}|#{ls("etc")}|#{found("*")}"
  if out != "home|test||err no such directory|home" {
    fail("got #{out}")
  }
}

test "a second fs fake adds to the first" {
  test.fake_fs({ "/a": "1" })
  test.fake_fs({ "/b": "2", "/a": "3" })
  out := "#{slurp("a")}#{slurp("b")}"
  if out != "32" {
    fail("got #{out}")
  }
}
"##,
    );
    let (report, ran) = run(&src);
    assert_eq!(report, "");
    assert_eq!(
        ran,
        [
            "main a chain of procs writes and reads the tree: ok".to_owned(),
            "main the files are written into the tree by name, and the paths are read from /: ok"
                .to_owned(),
            "main a test with no fs fake but an sh fake has the empty tree: ok".to_owned(),
            "main a second fs fake adds to the first: ok".to_owned(),
        ]
    );
}

#[test]
fn two_tests_do_not_share_a_tree() {
    let src = with_fs_tests(
        r##"test "writes" {
  test.fake_fs({ "/shared.txt": "1" })
  save("a.md", "x")
  if slurp("shared.txt") != "1" {
    fail("no file")
  }
}

test "reads" {
  test.fake_sh("*", Ok(""))
  out := "#{ls("/")}|#{slurp("shared.txt")}|#{ls("notes")}"
  if out != "home|err no such file at shared.txt|err no such directory" {
    fail("got #{out}")
  }
}
"##,
    );
    let (report, ran) = run(&src);
    assert_eq!(report, "");
    assert_eq!(
        ran,
        ["main writes: ok".to_owned(), "main reads: ok".to_owned()]
    );
}

#[test]
fn a_failing_fs_call_gives_the_engines_error_and_a_seed_that_cannot_be_written_fails() {
    let src = with_fs_tests(
        r##"test "errors" {
  test.fake_fs({ "/d/f": "x" })
  out := "#{slurp("/d")}|#{slurp("/nope")}|#{ls("/d/f")}|#{ls("/nope")}|#{found("a**")}|#{found("")}"
  want := "err is a directory at /d|err no such file at /nope|err not a directory|err no such directory|err ** must be a whole name between separators, as in \"docs/**/*.md\"|err the pattern is empty"
  if out != want {
    fail("got #{out}")
  }
}

test "a seed under a file" {
  test.fake_fs({ "/d": "x", "/d/f": "y" })
}

test "a seed over a directory" {
  test.fake_fs({ "/home": "x" })
}
"##,
    );
    let (report, ran) = run(&src);
    assert_eq!(report, "");
    let (under, over) = (
        line_of(&src, "\"/d\": \"x\", \"/d/f\""),
        line_of(&src, "\"/home\": \"x\""),
    );
    assert_eq!(
        ran,
        [
            "main errors: ok".to_owned(),
            format!("main a seed under a file: FAIL test.fake_fs could not write /d/f: Not a directory (os error 20) (daemon.afk:{under})"),
            format!("main a seed over a directory: FAIL test.fake_fs could not write /home: is a directory (daemon.afk:{over})"),
        ]
    );
}

#[test]
fn the_same_fs_tests_without_a_fake_keep_the_load_error() {
    let src = with_fs_tests(
        r#"test "unfaked proc" {
  _ = slurp("etc/motd")
}

test "unfaked chain" {
  _ = report()
}

test "unfaked in the body" {
  _ = fs.read_file("etc/motd")
}

test "unfaked path" {
  _ = path.abs("x")
}
"#,
    );
    let report = check(&src);
    let at = |needle: &str| line_of(&src, needle);
    for (test, what, line, through) in [
        (
            "unfaked proc",
            "fs.read_file",
            at("match fs.read_file(p)"),
            "",
        ),
        (
            "unfaked chain",
            "fs.make_dir",
            at("_ = fs.make_dir(DIR"),
            ", through report -> save",
        ),
        (
            "unfaked in the body",
            "fs.read_file",
            at("_ = fs.read_file("),
            "",
        ),
        ("unfaked path", "path.abs", at("_ = path.abs("), ""),
    ] {
        let said = format!(
            "error: test \"{test}\" cannot run at load: it reaches {what} at daemon.afk:{line}{through}\n"
        );
        assert!(report.contains(&said), "{said}\n{report}");
    }
    assert_eq!(report.matches(": error: ").count(), 4, "{report}");
}

#[test]
fn a_withable_in_a_faked_test_is_still_the_with_error() {
    let src = with_fs_tests(
        r#"test "temp" {
  test.fake_fs({})
  with fs.temp_dir() {
    _ = fs.write_file("x", "")
  }
}

test "lock" {
  test.fake_fs({})
  with fs.lock("x.lock") {
    _ = fs.write_file("x", "")
  }
}
"#,
    );
    let report = check(&src);
    let at = |needle: &str| line_of(&src, needle);
    for (test, line) in [
        ("temp", at("with fs.temp_dir()")),
        ("lock", at("with fs.lock(")),
    ] {
        let said = format!(
            "error: test \"{test}\" cannot run at load: it reaches a `with` at daemon.afk:{line}\n"
        );
        assert!(report.contains(&said), "{said}\n{report}");
    }
    assert_eq!(report.matches(": error: ").count(), 2, "{report}");
}

#[test]
fn test_fake_fs_outside_a_test_block_is_the_one_error() {
    let src = r#"import "std:test"

go :: proc() {
  test.fake_fs({ "/a": "日本" })
}

piped :: proc(files: map[str, str]) {
  files |> test.fake_fs()
}

LIMIT :: test.fake_fs({ })
"#;
    let report = check(src);
    assert_eq!(
        report
            .matches("error: test.fake_fs is only for tests\n")
            .count(),
        3,
        "{report}"
    );
    assert_eq!(
        report.matches("  hint: call it in a test block\n").count(),
        3,
        "{report}"
    );
    assert_eq!(report.matches(": error: ").count(), 3, "{report}");
    assert!(!report.contains("cannot run at load"), "{report}");
}

#[test]
fn test_fake_fs_takes_a_map_of_text() {
    for (files, said) in [
        (
            "[\"a\"]",
            "error: expected map[str, str], found list[str]\n",
        ),
        ("{ \"/a\": 1 }", "error: expected str, found int\n"),
        ("\"/a\"", "error: expected map[str, str], found str\n"),
    ] {
        let src = format!("import \"std:test\"\n\ntest \"t\" {{\n  test.fake_fs({files})\n}}\n");
        let report = check(&src);
        assert!(report.contains(said), "{files}:\n{report}");
        assert_eq!(report.matches(": error: ").count(), 1, "{files}:\n{report}");
    }
}
