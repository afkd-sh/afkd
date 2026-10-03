//! Procs through the type checker (lang-v2 §5.3, §7.6, §7.9, §8): every §18.2 "Procs"
//! check, each as the full §18.1 text a user reads, the parser's and resolver's
//! diagnostics first.

mod support;

use support::{assert_typecheck, config_dir, provider};

/// The main file of a tree whose package `apps` holds the files under test.
const MAIN: (&str, &str) = ("daemon.afkd", "\nimport \"apps\"\n");

#[test]
fn every_path_of_a_typed_proc_returns() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/paths.afkd",
            r##"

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

Decision :: enum { go, stop, wait }

decide :: proc(ok: bool) -> Decision {
  if ok {
    return .go
  } else if !ok {
    fail "not ok: 日本語の理由"
  } else {
    return .wait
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
        r#"apps/paths.afkd:5:1: error: proc "pick" can reach its end without returning string
}
^
  hint: end every path with return or fail
apps/paths.afkd:11:1: error: proc "scan" can reach its end without returning int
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
            "apps/returns.afkd",
            r##"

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
  on_run(run: afkd.Run) {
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
        r#"apps/returns.afkd:5:10: error: proc "notify" declares no return type, so return takes no value
  return msg
         ^^^
  hint: declare one with -> T after the parameters
apps/returns.afkd:9:3: error: return needs a value of type int
  return
  ^^^^^^
  hint: return an int: return …
apps/returns.afkd:13:10: error: expected string, found int
  return 42
         ^^
  note: label returns string (apps/returns.afkd:12)
  hint: write "42"
apps/returns.afkd:18:12: error: a slot returns no value
    return 1
           ^
  hint: a slot returns nothing: write `return` alone, keep the value in a local, or `fail "reason"`
"#,
    );
}

#[test]
fn parameters_are_ordered_typed_and_load_time() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/params.afkd",
            r##"

TRIES :: 3

retry :: proc(cmd: string, tries := TRIES, pause) { }
ship :: proc(target: string, ~dry: bool = false, force: bool) { }
poll :: proc(tries := 3, cmd: string) { }
outcome :: proc(cmd: string) -> afkd.Result { }
scoped :: proc(s: afkd.Scope) { }
defaults :: proc(~tries: int = "three", ~stamp := sh("date"), ~who := self, ~dir := run.scratch_dir, ~seen: list[string] = [ ]) { }
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/params.afkd:5:44: error: parameter `pause` needs a type or a default
retry :: proc(cmd: string, tries := TRIES, pause) { }
                                           ^^^^^
  hint: write `pause: T`, `pause := default` or `pause: T = default`
apps/params.afkd:8:33: error: afkd.Result cannot be a parameter or return type
outcome :: proc(cmd: string) -> afkd.Result { }
                                ^^^^^^^^^^^
  hint: afkd.Result, afkd.Process_Result, the reply types and afkd.Scope exist only as locals; pass or return the field you need, such as r.ok
apps/params.afkd:9:19: error: afkd.Scope cannot be a parameter or return type
scoped :: proc(s: afkd.Scope) { }
                  ^^^^^^^^^^
  hint: afkd.Result, afkd.Process_Result, the reply types and afkd.Scope exist only as locals; pass or return the field you need, such as r.ok
apps/params.afkd:10:71: error: self is valid only in a service's own slots
defaults :: proc(~tries: int = "three", ~stamp := sh("date"), ~who := self, ~dir := run.scratch_dir, ~seen: list[string] = [ ]) { }
                                                                      ^^^^
  hint: a proc takes the service as a parameter, such as s: afkd.Service, and the slot passes self
apps/params.afkd:10:85: error: unknown name "run"
defaults :: proc(~tries: int = "three", ~stamp := sh("date"), ~who := self, ~dir := run.scratch_dir, ~seen: list[string] = [ ]) { }
                                                                                    ^^^
  hint: there is no run namespace: run data is a run slot's first parameter, as in on_run(run: afkd.Run) { … }, and a proc takes it as run: afkd.Run
apps/params.afkd:6:50: error: positional parameter force follows a named-only one
ship :: proc(target: string, ~dry: bool = false, force: bool) { }
                                                 ^^^^^
  hint: move force before the ~ parameters
apps/params.afkd:7:26: error: required parameter cmd follows a defaulted one
poll :: proc(tries := 3, cmd: string) { }
                         ^^^
  hint: move cmd before the defaulted parameters, or give it a default
apps/params.afkd:8:47: error: proc "outcome" can reach its end without returning afkd.Result
outcome :: proc(cmd: string) -> afkd.Result { }
                                              ^
  hint: end every path with return or fail
apps/params.afkd:10:32: error: expected int, found string
defaults :: proc(~tries: int = "three", ~stamp := sh("date"), ~who := self, ~dir := run.scratch_dir, ~seen: list[string] = [ ]) { }
                               ^^^^^^^
  note: parameter tries is declared here (apps/params.afkd:10)
apps/params.afkd:10:51: error: a default is a load-time value: literals and constants
defaults :: proc(~tries: int = "three", ~stamp := sh("date"), ~who := self, ~dir := run.scratch_dir, ~seen: list[string] = [ ]) { }
                                                  ^^^^^^^^^^
  hint: use a literal or a constant; compute anything else in the body
"#,
    );
}

#[test]
fn recursion_is_an_error() {
    // Imports are acyclic (§3.4), so a cycle stays inside one package; here it spans
    // two of its files. Each cycle is reported once, at its first call.
    let dir = config_dir(&[
        ("daemon.afkd", "\nimport \"apps\"\nimport \"shared\"\n"),
        (
            "apps/a.afkd",
            r##"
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
            "apps/b.afkd",
            r##"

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
            "shared/shared.afkd",
            "\n\nhelper :: proc() {\n  $ true\n}\n",
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/a.afkd:6:5: error: recursive call: apps.countdown -> apps.countdown
    countdown(n - 1)
    ^^^^^^^^^^^^^^^^
  hint: a proc cannot call itself, directly or through other procs
apps/a.afkd:11:3: error: recursive call: apps.plan -> apps.review -> apps.revise -> apps.plan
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
            "apps/stmts.afkd",
            r##"
import "@test/kanban"

critic :: agent(claude) { model "opus" }

is_ready :: proc() -> bool { return true }
notify :: proc(msg: string) {
  $ echo #{msg}
}

checks :: proc(xs: list[string], path: string, card: kanban.Card) {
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
  kanban.comment(card, "done")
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
        r#"apps/stmts.afkd:12:3: error: the int that len returns is discarded
  len(xs)
  ^^^^^^^
  hint: use it, as in a condition or an assignment, or drop the call
apps/stmts.afkd:14:3: error: an expression statement must be a call or a send
  n + 1
  ^^^^^
  hint: assign it to a local with :=, or remove it
apps/stmts.afkd:15:3: error: the bool that fs.is_file returns is discarded
  fs.is_file(path)
  ^^^^^^^^^^^^^^^^
  hint: use it, as in a condition or an assignment, or drop the call
apps/stmts.afkd:16:3: error: the bool that is_ready returns is discarded
  is_ready()
  ^^^^^^^^^^
  hint: use it, as in a condition or an assignment, or drop the call
apps/stmts.afkd:17:3: error: the bool that git.is_merged returns is discarded
  (git.is_merged("HEAD", into="origin/master"))
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: use it, as in a condition or an assignment, or drop the call
apps/stmts.afkd:18:3: error: an expression statement must be a call or a send
  "literal"
  ^^^^^^^^^
  hint: assign it to a local with :=, or remove it
apps/stmts.afkd:27:8: error: notify returns nothing, so it is a statement only
  y := notify("x")
       ^^^^^^^^^^^
  hint: call it on a line of its own
apps/stmts.afkd:28:8: error: sleep returns nothing, so it is a statement only
  z := sleep(1s)
       ^^^^^^^^^
  hint: call it on a line of its own
"#,
    );
}
