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
            r##"import "core:fs"; import "core:git"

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
    fail("not ok: 日本語の理由")
  } else {
    return .wait
  }
}

version :: proc() -> string {
  with git.worktree("origin/master") {
    text, _ := fs.read_file("VERSION")
    return text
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
  hint: end every path with return or fail(…)
apps/paths.afkd:11:1: error: proc "scan" can reach its end without returning int
}
^
  hint: end every path with return or fail(…)
"#,
    );
}

#[test]
fn return_values_follow_the_signature() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/returns.afkd",
            r##"import "core"; import "core:schedule"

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
  on_run(run: core.Run) {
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
  hint: a slot returns nothing: write `return` alone, keep the value in a local, or `fail(reason)`
"#,
    );
}

#[test]
fn parameters_are_ordered_typed_and_load_time() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/params.afkd",
            r##"import "core"; import "core:fs"

TRIES :: 3

retry :: proc(cmd: string, tries := TRIES, pause) { }
ship :: proc(target: string, ~dry: bool = false, force: bool) { }
poll :: proc(tries := 3, cmd: string) { }
outcome :: proc(cmd: string) -> fs.Error? { }
scoped :: proc(s: core.Scope) { }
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
apps/params.afkd:9:19: error: core.Scope cannot be a parameter or return type
scoped :: proc(s: core.Scope) { }
                  ^^^^^^^^^^
  hint: a core.Scope is valid only directly after with: call the withable there, as in with git.worktree(rev) { … }
apps/params.afkd:10:71: error: self is valid only in a service's own slots
defaults :: proc(~tries: int = "three", ~stamp := sh("date"), ~who := self, ~dir := run.scratch_dir, ~seen: list[string] = [ ]) { }
                                                                      ^^^^
  hint: a proc takes the service as a parameter, such as s: core.Service, and the slot passes self
apps/params.afkd:10:85: error: unknown name "run"
defaults :: proc(~tries: int = "three", ~stamp := sh("date"), ~who := self, ~dir := run.scratch_dir, ~seen: list[string] = [ ]) { }
                                                                                    ^^^
  hint: there is no run namespace: run data is a run slot's first parameter, as in on_run(run: core.Run) { … }, and a proc takes it as run: core.Run
apps/params.afkd:6:50: error: positional parameter force follows a named-only one
ship :: proc(target: string, ~dry: bool = false, force: bool) { }
                                                 ^^^^^
  hint: move force before the ~ parameters
apps/params.afkd:7:26: error: required parameter cmd follows a defaulted one
poll :: proc(tries := 3, cmd: string) { }
                         ^^^
  hint: move cmd before the defaulted parameters, or give it a default
apps/params.afkd:8:45: error: proc "outcome" can reach its end without returning fs.Error?
outcome :: proc(cmd: string) -> fs.Error? { }
                                            ^
  hint: end every path with return or fail(…)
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
            r##"import "core:fs"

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
fn every_unused_call_value_warns_with_a_hint_for_its_type() {
    // §7.9: no call fails the run by itself, so a call or send whose value is never used
    // is one warning, whatever it returns, with a hint for its type: a result or reply is
    // checked through `.ok`, an error against `nil`, several values are destructured,
    // anything else is used. A call of no value, of an unknown one, and a withable (the
    // scope error's) do not warn; an expression that is not a call or a send is an error.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/stmts.afkd",
            r##"import "core"; import "core:daemon"; import "core:fs"; import "core:git"; import "core:time"; import "vendor:claude"
import "@test/kanban"

critic :: agent(claude) { model "opus" }

is_ready :: proc() -> bool { return true }
notify :: proc(msg: string) {
  $ echo #{msg}
}
checked :: proc() -> core.Process_Result { return sh("make lint — 日本") }
wrapped :: proc(path: string) -> fs.Error? { return fs.make_dir(path) }

checks :: proc(xs: list[string], path: string, card: kanban.Card, web: core.Service, m: map[int]) {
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
  kanban.comment(card, "done — 完了 ✓")
  (time.sleep(1s))
  y := notify("x")
  z := time.sleep(1s)
  fs.make_dir("#{path}/ünï")
  daemon.stop(web)
  checked()
  wrapped(path)
  claude.session_open(critic)
  delete_key(m, "k")
  git.worktree("main")
  nope()
}
"##,
        ),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"apps/stmts.afkd:38:3: error: unknown name "nope"
  nope()
  ^^^^
  hint: did you mean "core"?
apps/stmts.afkd:14:3: warning: the int that len returns is never used
  len(xs)
  ^^^^^^^
  hint: use it, as in a condition or an assignment, or drop it with _ = len(…)
apps/stmts.afkd:16:3: error: an expression statement must be a call or a send
  n + 1
  ^^^^^
  hint: assign it to a local with :=, or remove it
apps/stmts.afkd:17:3: warning: the bool that fs.is_file returns is never used
  fs.is_file(path)
  ^^^^^^^^^^^^^^^^
  hint: use it, as in a condition or an assignment, or drop it with _ = fs.is_file(…)
apps/stmts.afkd:18:3: warning: the bool that is_ready returns is never used
  is_ready()
  ^^^^^^^^^^
  hint: use it, as in a condition or an assignment, or drop it with _ = is_ready(…)
apps/stmts.afkd:19:3: warning: the 2 values that git.is_merged returns are never used
  (git.is_merged("HEAD", into="origin/master"))
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: use them: merged, err := git.is_merged(…), or drop them with _ = git.is_merged(…)
apps/stmts.afkd:20:3: error: an expression statement must be a call or a send
  "literal"
  ^^^^^^^^^
  hint: assign it to a local with :=, or remove it
apps/stmts.afkd:21:3: warning: the core.Process_Result that sh returns is never used
  sh("cargo test")
  ^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
apps/stmts.afkd:22:3: warning: the core.Process_Result that git.fetch returns is never used
  git.fetch("origin", "master")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := git.fetch(…) then if !r.ok { fail(r.error) }, or drop it with _ = git.fetch(…)
apps/stmts.afkd:23:3: warning: the claude.Reply that critic <- … returns is never used
  critic <- `
  ^^^^^^^^^^^
  hint: check it, as in r := critic <- … then if !r.ok { fail(r.error) }, or drop it with _ = critic <- …
apps/stmts.afkd:27:3: warning: the kanban.Error? that kanban.comment returns is never used
  kanban.comment(card, "done — 完了 ✓")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.comment(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.comment(…)
apps/stmts.afkd:29:8: error: notify returns nothing, so it is a statement only
  y := notify("x")
       ^^^^^^^^^^^
  hint: call it on a line of its own
apps/stmts.afkd:30:8: error: time.sleep returns nothing, so it is a statement only
  z := time.sleep(1s)
       ^^^^^^^^^^^^^^
  hint: call it on a line of its own
apps/stmts.afkd:31:3: warning: the fs.Error? that fs.make_dir returns is never used
  fs.make_dir("#{path}/ünï")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := fs.make_dir(…) then if err != nil { fail(err.message) }, or drop it with _ = fs.make_dir(…)
apps/stmts.afkd:32:3: warning: the daemon.Error? that daemon.stop returns is never used
  daemon.stop(web)
  ^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.stop(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.stop(…)
apps/stmts.afkd:33:3: warning: the core.Process_Result that checked returns is never used
  checked()
  ^^^^^^^^^
  hint: check it, as in r := checked(…) then if !r.ok { fail(r.error) }, or drop it with _ = checked(…)
apps/stmts.afkd:34:3: warning: the fs.Error? that wrapped returns is never used
  wrapped(path)
  ^^^^^^^^^^^^^
  hint: check it, as in err := wrapped(…) then if err != nil { fail(err.message) }, or drop it with _ = wrapped(…)
apps/stmts.afkd:35:3: warning: the claude.Session that claude.session_open returns is never used
  claude.session_open(critic)
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: use it, as in a condition or an assignment, or drop it with _ = claude.session_open(…)
apps/stmts.afkd:37:3: error: a core.Scope is valid only directly after with
  git.worktree("main")
  ^^^^^^^^^^^^^^^^^^^^
  hint: enter it: with git.worktree("main") { … }
"##,
    );
}

#[test]
fn a_used_call_value_does_not_warn() {
    // Assigned, to a name or to `_`, read in a condition, passed, returned or stored: each
    // is a use, so none warns (§7.9).
    let dir = config_dir(&[
        MAIN,
        (
            "apps/used.afkd",
            r##"import "core"; import "core:fs"; import "core:git"; import "vendor:claude"
import "@test/kanban"

critic :: agent(claude) { model "opus" }

report :: proc(r: core.Process_Result) {
  $ echo #{r.code}
}

uses :: proc(p: string, card: kanban.Card) -> core.Process_Result {
  _ = sh("make lint — 日本")
  _ = critic <- "review ✓"
  _ = git.is_merged("HEAD", into="origin/master")
  _ = kanban.comment(card, "done")
  r := sh("cargo test --workspace")
  err := fs.make_dir("#{p}/ünï")
  reply := critic <- `
    Review the tree. 日本語でも可。
    `
  if sh("make check").ok {
    $ echo #{r.ok} #{err == nil} #{reply.ok}
  }
  if fs.make_dir(p) != nil {
    report(sh("make clean"))
  }
  rs := [ sh("a"), sh("b") ]
  $ echo #{len(rs)}
  return sh("make")
}
"##,
        ),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(dir.path(), &installed, &[], "");
}
