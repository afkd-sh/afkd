//! Procs through the type checker (lang-v2 §5.3, §7.6, §7.9, §8): every §18.2 "Procs"
//! check, each as the full §18.1 text a user reads, the parser's and resolver's
//! diagnostics first.

mod support;

use support::{assert_typecheck, config_dir, provider};

/// The main file of a tree whose package `afkd` holds the files under test.
const MAIN: (&str, &str) = ("afkd.conf", "package main\nimport \"afkd\"\n");

#[test]
fn every_path_of_a_typed_proc_returns() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/paths.conf",
            r##"package afkd

pick :: proc(ok: bool) -> string {
  if ok { return "yes" }
}

scan :: proc(xs: list[string]) -> int {
  for x in xs {
    return len(x)
  }
}

first :: proc(xs: list[string]) -> string {
  for x in xs {
    return x
  }
  return ""
}

decide :: proc(ok: bool) -> "go" | "stop" | "wait" {
  if ok {
    return "go"
  } else if !ok {
    fail "not ok: 日本語の理由"
  } else {
    return "wait"
  }
}

version :: proc() -> string {
  with git.worktree("origin/master") {
    return fs.read("VERSION")
  }
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"afkd/paths.conf:5:1: error: proc "pick" can reach its end without returning string
}
^
  hint: end every path with return or fail
afkd/paths.conf:11:1: error: proc "scan" can reach its end without returning int
}
^
  hint: end every path with return or fail
"#,
    );
}

#[test]
fn return_values_follow_the_signature() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/returns.conf",
            r##"package afkd

notify :: proc(msg: string) {
  $ echo #{msg}
  return msg
}

count :: proc() -> int {
  return
}

label :: proc() -> string {
  return 42
}

nightly :: service(manual) {
  on_run {
    return 1
  }
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"afkd/returns.conf:5:10: error: proc "notify" declares no return type, so return takes no value
  return msg
         ^^^
  hint: declare one with -> T after the parameters
afkd/returns.conf:9:3: error: return needs a value of type int
  return
  ^^^^^^
afkd/returns.conf:13:10: error: expected string, found int
  return 42
         ^^
  note: label returns string
afkd/returns.conf:18:12: error: a slot returns no value
    return 1
           ^
"#,
    );
}

#[test]
fn parameters_are_ordered_typed_and_load_time() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/params.conf",
            r##"package afkd

TRIES :: 3

retry :: proc(cmd: string, tries := TRIES, pause) { }
ship :: proc(target: string, ~dry: bool = false, force: bool) { }
poll :: proc(tries := 3, cmd: string) { }
outcome :: proc(cmd: string) -> result { }
scoped :: proc(s: scope) { }
defaults :: proc(~tries: int = "three", ~stamp := sh("date"), ~who := self, ~dir := run.scratch_dir, ~seen: list[string] = [ ]) { }
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"afkd/params.conf:5:44: error: parameter `pause` needs a type or a default
retry :: proc(cmd: string, tries := TRIES, pause) { }
                                           ^^^^^
  hint: write `pause: T`, `pause := default` or `pause: T = default`
afkd/params.conf:8:33: error: `result` cannot be a parameter or return type
outcome :: proc(cmd: string) -> result { }
                                ^^^^^^
  hint: result, reply and scope values exist only as locals (lang-v2 §5.1); pass or return the field you need, such as r.ok
afkd/params.conf:9:19: error: `scope` cannot be a parameter or return type
scoped :: proc(s: scope) { }
                  ^^^^^
  hint: result, reply and scope values exist only as locals (lang-v2 §5.1); pass or return the field you need, such as r.ok
afkd/params.conf:6:50: error: positional parameter force follows a named-only one
ship :: proc(target: string, ~dry: bool = false, force: bool) { }
                                                 ^^^^^
afkd/params.conf:7:26: error: required parameter cmd follows a defaulted one
poll :: proc(tries := 3, cmd: string) { }
                         ^^^
afkd/params.conf:10:32: error: expected int, found string
defaults :: proc(~tries: int = "three", ~stamp := sh("date"), ~who := self, ~dir := run.scratch_dir, ~seen: list[string] = [ ]) { }
                               ^^^^^^^
afkd/params.conf:10:51: error: a default is a load-time value: literals and constants
defaults :: proc(~tries: int = "three", ~stamp := sh("date"), ~who := self, ~dir := run.scratch_dir, ~seen: list[string] = [ ]) { }
                                                  ^^^^^^^^^^
afkd/params.conf:10:71: error: a default is a load-time value: literals and constants
defaults :: proc(~tries: int = "three", ~stamp := sh("date"), ~who := self, ~dir := run.scratch_dir, ~seen: list[string] = [ ]) { }
                                                                      ^^^^
afkd/params.conf:10:85: error: a default is a load-time value: literals and constants
defaults :: proc(~tries: int = "three", ~stamp := sh("date"), ~who := self, ~dir := run.scratch_dir, ~seen: list[string] = [ ]) { }
                                                                                    ^^^^^^^^^^^^^^^
"#,
    );
}

#[test]
fn recursion_is_an_error() {
    // Imports are acyclic (§3.4), so a cycle stays inside one package; here it spans
    // two of its files. Each cycle is reported once, at its first call.
    let dir = config_dir(&[
        (
            "afkd.conf",
            "package main\nimport \"afkd\"\nimport \"shared\"\n",
        ),
        (
            "afkd/a.conf",
            r##"package afkd
import "shared"

countdown :: proc(n: int) {
  if n > 0 {
    countdown(n - 1)
  }
}

plan :: proc() {
  review()
  shared.helper()
}
"##,
        ),
        (
            "afkd/b.conf",
            r##"package afkd

review :: proc() {
  if !fs.is_file("plan.ok") {
    revise()
  }
}

revise :: proc() {
  plan()
}
"##,
        ),
        (
            "shared/shared.conf",
            "package shared\n\nhelper :: proc() {\n  $ true\n}\n",
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"afkd/a.conf:6:5: error: recursive call: afkd.countdown -> afkd.countdown
    countdown(n - 1)
    ^^^^^^^^^^^^^^^^
  hint: a proc cannot call itself, directly or through other procs
afkd/a.conf:11:3: error: recursive call: afkd.plan -> afkd.review -> afkd.revise -> afkd.plan
  review()
  ^^^^^^^^
  hint: a proc cannot call itself, directly or through other procs
"#,
    );
}

#[test]
fn an_expression_statement_is_a_call_or_a_send() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/stmts.conf",
            r##"package afkd
import "@test/kanban"

critic :: agent(claude) { model "opus" }

is_ready :: proc() -> bool { return true }
notify :: proc(msg: string) {
  $ echo #{msg}
}

checks :: proc(xs: list[string], path: string) {
  len(xs)
  n := 1
  n + 1
  fs.is_file(path)
  is_ready()
  (git.is_merged("HEAD", into="origin/master"))
  "literal"
  sh("cargo test")
  git.fetch("origin", "master")
  critic <- `
    Review the tree. 日本語でも可。
    `
  notify("x")
  kanban.comment("done")
  (sleep(1s))
  y := notify("x")
  z := sleep(1s)
}
"##,
        ),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r#"afkd/stmts.conf:12:3: error: the int that len returns is discarded
  len(xs)
  ^^^^^^^
  hint: use it, as in a condition or an assignment, or drop the call
afkd/stmts.conf:14:3: error: an expression statement must be a call or a send
  n + 1
  ^^^^^
afkd/stmts.conf:15:3: error: the bool that fs.is_file returns is discarded
  fs.is_file(path)
  ^^^^^^^^^^^^^^^^
  hint: use it, as in a condition or an assignment, or drop the call
afkd/stmts.conf:16:3: error: the bool that is_ready returns is discarded
  is_ready()
  ^^^^^^^^^^
  hint: use it, as in a condition or an assignment, or drop the call
afkd/stmts.conf:17:3: error: the bool that git.is_merged returns is discarded
  (git.is_merged("HEAD", into="origin/master"))
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: use it, as in a condition or an assignment, or drop the call
afkd/stmts.conf:18:3: error: an expression statement must be a call or a send
  "literal"
  ^^^^^^^^^
afkd/stmts.conf:27:8: error: notify returns nothing, so it is a statement only
  y := notify("x")
       ^^^^^^^^^^^
afkd/stmts.conf:28:8: error: sleep returns nothing, so it is a statement only
  z := sleep(1s)
       ^^^^^^^^^
"#,
    );
}
