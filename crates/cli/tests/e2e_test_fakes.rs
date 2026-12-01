//! End-to-end **faked tests** (reference §19.6): the real `afkd test` over a configuration whose
//! proc runs `sh` with an interpolated command and a `$ touch` line, and tests that fake them
//! with `test.fake_sh`. A matched command runs nothing, a command no fake answers fails its
//! test with the words below, and `afkd test -h` is the screen that shows how. A second config
//! fetches a URL with `net.http_get` and fakes the network with `test.fake_http`: a matched URL
//! is answered, and one no fake matches fails its test.

use std::path::Path;

use crate::common::*;

/// The config's text, a `touch` of `marker`, a file only a real run would create.
fn config(marker: &Path) -> String {
    let marker = marker.display();
    format!(
        r#"import "afkd"; import "svc:manual"; import "std:test"

hello :: service(manual) {{
  on_run proc(run: afkd.Run) {{
    $ true
  }}
}}

log_of :: proc(rev: str) -> str {{
  r := sh("git log --oneline #{{rev}}")
  if Ok(out) := r {{
    return out.stdout
  }}
  ""
}}

stamp :: proc() {{
  $ touch {marker}
}}

test "a faked log is answered" {{
  test.fake_sh("git log --oneline *", Ok("abc fix: 日本\n"))
  log := log_of("feature/日本 x")
  if log != "abc fix: 日本\n" {{
    fail("got #{{log}}")
  }}
}}

test "an unmatched command fails" {{
  test.fake_sh("git status", Ok(""))
  _ = log_of("main")
}}

test "a matched touch runs nothing" {{
  test.fake_sh("touch *", Ok(""))
  stamp()
}}
"#
    )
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
fn a_faked_test_passes_an_unmatched_command_fails_and_a_matched_one_runs_nothing() {
    let dir = dir_with_config("");
    let marker = dir.path().join("marker");
    let text = config(&marker);
    std::fs::write(daemon_afk(dir.path()), &text).expect("write daemon.afk");

    let (code, stdout, stderr) = afkd_test(dir.path(), &[]);
    assert_eq!((code, stderr.as_str()), (Some(1), ""), "stdout=\n{stdout}");
    let line = line_of(&text, "r := sh(");
    assert_eq!(
        stdout,
        format!(
            "ok   main  a faked log is answered\n\
             FAIL main  an unmatched command fails: no test.fake_sh answers git log --oneline main (daemon.afk:{line})\n\
             ok   main  a matched touch runs nothing\n\
             2 passed, 1 failed\n"
        )
    );
    assert!(!marker.exists(), "a faked `$ touch` ran nothing");
}

/// A config whose proc fetches a URL with `net.http_get`, reached through a second proc, and two
/// tests: one fakes the URL, the other a different one.
const HTTP_CONFIG: &str = r#"import "afkd"; import "svc:manual"; import "std:net"; import "std:test"

hello :: service(manual) {
  on_run proc(run: afkd.Run) {
    $ true
  }
}

fetch :: proc(url: str) -> str {
  match net.http_get(url) {
    Ok(r) => return r.body
    Err(e) => return e.message
  }
}

latest :: proc() -> str {
  return fetch("https://api.example.com/v2/latest")
}

test "a faked fetch is answered" {
  test.fake_http("https://api.example.com/*", Ok({ status: 200, body: "v2 日本" }))
  got := latest()
  if got != "v2 日本" {
    fail("got #{got}")
  }
}

test "an unmatched URL fails" {
  test.fake_http("https://other.example.com/*", Ok({ status: 200, body: "" }))
  _ = latest()
}
"#;

#[test]
fn a_faked_fetch_passes_and_an_unmatched_url_fails_with_its_message() {
    let dir = dir_with_config("");
    std::fs::write(daemon_afk(dir.path()), HTTP_CONFIG).expect("write daemon.afk");

    let (code, stdout, stderr) = afkd_test(dir.path(), &[]);
    assert_eq!((code, stderr.as_str()), (Some(1), ""), "stdout=\n{stdout}");
    let line = line_of(HTTP_CONFIG, "match net.http_get(url)");
    assert_eq!(
        stdout,
        format!(
            "ok   main  a faked fetch is answered\n\
             FAIL main  an unmatched URL fails: no test.fake_http answers https://api.example.com/v2/latest (daemon.afk:{line})\n\
             1 passed, 1 failed\n"
        )
    );
}

#[test]
fn a_faked_test_alone_exits_0() {
    let dir = dir_with_config("");
    let text = config(&dir.path().join("marker"));
    std::fs::write(daemon_afk(dir.path()), &text).expect("write daemon.afk");
    let (code, stdout, stderr) = afkd_test(dir.path(), &["faked log", "matched touch"]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""), "stdout=\n{stdout}");
    assert_eq!(
        stdout,
        "ok   main  a faked log is answered\n\
         ok   main  a matched touch runs nothing\n\
         2 passed, 0 failed\n"
    );
    assert!(!dir.path().join("marker").exists());
}

#[test]
fn test_help_prints_the_test_screen_and_exits_0() {
    let dir = dir_with_config("");
    for flag in ["-h", "--help"] {
        let (code, stdout, stderr) = afkd_test(dir.path(), &[flag]);
        assert_eq!((code, stderr.as_str()), (Some(0), ""), "{flag}");
        assert!(stdout.starts_with("afkd test "), "{flag}: {stdout}");
        for want in [
            "afkd test [PATH] [NAME…]",
            "--update",
            "FAKES",
            "import \"std:test\"",
            "test.fake_sh(command, answer)",
            "Ok(text)",
            "Err({ code, message, stdout, stderr })",
            "test.fake_http(url, answer)",
            "Ok({ status, body, headers })",
            "Err({ message })",
            "no test.fake_http answers <url>",
        ] {
            assert!(stdout.contains(want), "{flag}: {want}\n{stdout}");
        }
        assert!(!stdout.contains("COMMANDS"), "{flag}: {stdout}");
    }
    // Every other command keeps the main screen.
    let out = run_subcommand_args(dir.path(), &["lint", "-h"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("COMMANDS"));
}
