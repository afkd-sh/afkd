//! Calls through the type checker (lang-v2 §6.6, §8.1, §8.2, §14): every §18.2
//! "Calls" check, each as the full §18.1 text a user reads, the resolver's
//! diagnostics first.

mod support;

use support::{assert_typecheck, config_dir, provider};

/// The main file of a tree whose package `apps` holds the files under test.
const MAIN: (&str, &str) = ("daemon.afkd", "\nimport \"apps\"\n");

/// §8's `retry`, and a proc with two required parameters.
const PROCS: (&str, &str) = (
    "apps/procs.afkd",
    r##"import "core:time"

retry :: proc(cmd: string, tries := 3, ~pause: duration = 5s) -> bool {
  for _ in 0..<tries {
    if sh(cmd).ok { return true }
    time.sleep(pause)
  }
  return false
}

deploy :: proc(target: string, version: string) {
  $ deploy #{target} #{version}
}
"##,
);

#[test]
fn callees_are_procs_and_functions() {
    let dir = config_dir(&[
        MAIN,
        PROCS,
        (
            "apps/callees.afkd",
            r##"import "core:fs"; import "core:git"; import "vendor:claude"

LIMIT :: 3
critic :: agent(claude) { model "opus" }
heavy :: queue { capacity 1 }

calls :: proc() {
  text := fs.reed_file("plan.md")
  git.fecth("origin", "master")
  critic("review the plan")
  LIMIT()
  heavy()
  n := 1
  n()
  ok := retry("cargo test")
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/callees.afkd:8:14: error: std namespace fs has no member "reed_file"
  text := fs.reed_file("plan.md")
             ^^^^^^^^^
  hint: did you mean "read_file"?
apps/callees.afkd:9:7: error: std namespace git has no member "fecth"
  git.fecth("origin", "master")
      ^^^^^
  hint: did you mean "fetch"?
apps/callees.afkd:10:3: error: agent "critic" is sent to, not called
  critic("review the plan")
  ^^^^^^
  hint: send it a prompt: critic <- prompt
apps/callees.afkd:11:3: error: constant "LIMIT" is not callable
  LIMIT()
  ^^^^^
  note: only procs, prelude functions, std functions and plugin actions are called
  hint: remove the ( ) to read it: LIMIT
apps/callees.afkd:12:3: error: queue "heavy" is not callable
  heavy()
  ^^^^^
  note: only procs, prelude functions, std functions and plugin actions are called
  hint: remove the ( ) to read it: heavy
apps/callees.afkd:14:3: error: local "n" is not callable
  n()
  ^
  note: only procs, prelude functions, std functions and plugin actions are called
  hint: remove the ( ) to read it: n
"#,
    );
}

#[test]
fn arguments_bind_by_position_then_name() {
    let dir = config_dir(&[
        MAIN,
        PROCS,
        (
            "apps/args.afkd",
            r##"import "core:fs"; import "core:git"

calls :: proc() {
  ok := false
  sh("cargo test", timout=5m)
  deploy()
  deploy("staging")
  ok, _ = git.is_merged("HEAD")
  sh("ls", cwd=".", cwd="/tmp")
  ok = retry("cargo test", cmd="cargo build")
  ok = retry(cmd="cargo test")
  sh("cargo test", 5m)
  sh(cwd="/tmp", "ls")
  text, _ := fs.read_file("a.md", "b.md")
  ok = retry(5)
  ok = retry("cargo test", 5, pause=1s)
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/args.afkd:5:3: warning: the core.Process_Result that sh returns is never used
  sh("cargo test", timout=5m)
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
apps/args.afkd:5:20: error: sh has no parameter "timout"
  sh("cargo test", timout=5m)
                   ^^^^^^
  hint: did you mean "timeout"?
apps/args.afkd:6:3: error: missing arguments target and version of deploy
  deploy()
  ^^^^^^^^
  note: deploy is declared here (apps/procs.afkd:11)
apps/args.afkd:7:3: error: missing argument version of deploy
  deploy("staging")
  ^^^^^^^^^^^^^^^^^
  note: deploy is declared here (apps/procs.afkd:11)
apps/args.afkd:8:11: error: missing argument into of git.is_merged
  ok, _ = git.is_merged("HEAD")
          ^^^^^^^^^^^^^^^^^^^^^
apps/args.afkd:9:3: warning: the core.Process_Result that sh returns is never used
  sh("ls", cwd=".", cwd="/tmp")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
apps/args.afkd:9:21: error: cwd is passed twice
  sh("ls", cwd=".", cwd="/tmp")
                    ^^^
  note: the first is here (apps/args.afkd:9)
  hint: remove one of them
apps/args.afkd:10:28: error: cmd is passed twice
  ok = retry("cargo test", cmd="cargo build")
                           ^^^
  note: the first is here (apps/args.afkd:10)
  hint: remove one of them
apps/args.afkd:11:14: error: cmd is positional
  ok = retry(cmd="cargo test")
             ^^^
  hint: pass it without the name: "cargo test"
apps/args.afkd:12:3: warning: the core.Process_Result that sh returns is never used
  sh("cargo test", 5m)
  ^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
apps/args.afkd:12:20: error: timeout is named-only
  sh("cargo test", 5m)
                   ^^
  hint: pass it by name: timeout=5m
apps/args.afkd:13:3: warning: the core.Process_Result that sh returns is never used
  sh(cwd="/tmp", "ls")
  ^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
apps/args.afkd:13:18: error: a positional argument cannot follow a named one
  sh(cwd="/tmp", "ls")
                 ^^^^
  hint: pass positional arguments first
apps/args.afkd:14:35: error: fs.read_file takes 1 positional argument
  text, _ := fs.read_file("a.md", "b.md")
                                  ^^^^^^
  hint: remove the extra argument
apps/args.afkd:15:14: error: expected string, found int
  ok = retry(5)
             ^
  note: parameter cmd of retry is declared here (apps/procs.afkd:3)
  hint: write "5"
"#,
    );
}

#[test]
fn std_functions_add_their_own_rules() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/std.afkd",
            r##"import "core"; import "core:daemon"; import "core:fs"; import "core:schedule"
import "@test/kanban"

MAX  :: 40
NONE :: 0

heavy :: queue { capacity 1 }

other :: service(manual) {
  on_run(run: core.Run) {
    $ echo other
  }
}

develop :: service(manual) {
  on_run(run: core.Run) {
    sh("./server --port 8788", detached=true, timeout=1m)
    daemon.start(self)
    daemon.stop(self, wait=true)
    daemon.restart(develop, wait=true)
    daemon.run(self, timeout=1m)
    daemon.stop(other, wait=false, timeout=1m)
    daemon.stop(other, timeout=5m)
    daemon.stop(self)
    daemon.set_capacity(heavy, 33)
    daemon.set_capacity(heavy, -1)
    daemon.set_capacity(heavy, MAX)
    daemon.set_capacity(heavy, 0)
    daemon.set_capacity(heavy, 32)
    parallel(max=0) {
      $ make a
    }
    parallel(max=NONE) {
      $ make b
    }
    parallel(max=2) {
      $ make c
    }
    fs.make_dir("cache/日本", parents=yes)
    kanban.archive("Review", at=.top)
  }
}
"##,
        ),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r#"apps/std.afkd:17:5: warning: the core.Process_Result that sh returns is never used
    sh("./server --port 8788", detached=true, timeout=1m)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
apps/std.afkd:17:47: error: detached=true cannot take a timeout
    sh("./server --port 8788", detached=true, timeout=1m)
                                              ^^^^^^^^^^
  hint: drop the timeout, or set detached=false
apps/std.afkd:18:5: warning: the daemon.Error? that daemon.start returns is never used
    daemon.start(self)
    ^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.start(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.start(…)
apps/std.afkd:18:18: error: a service cannot start itself: it is already running
    daemon.start(self)
                 ^^^^
  hint: restart it with daemon.restart(self)
apps/std.afkd:19:5: warning: the daemon.Error? that daemon.stop returns is never used
    daemon.stop(self, wait=true)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.stop(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.stop(…)
apps/std.afkd:19:23: error: a service cannot wait on itself
    daemon.stop(self, wait=true)
                      ^^^^^^^^^
  hint: drop wait=true: the call happens after this slot returns
apps/std.afkd:20:5: warning: the daemon.Error? that daemon.restart returns is never used
    daemon.restart(develop, wait=true)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.restart(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.restart(…)
apps/std.afkd:20:29: error: a service cannot wait on itself
    daemon.restart(develop, wait=true)
                            ^^^^^^^^^
  hint: drop wait=true: the call happens after this slot returns
apps/std.afkd:21:5: warning: the daemon.Error? that daemon.run returns is never used
    daemon.run(self, timeout=1m)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.run(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.run(…)
apps/std.afkd:21:22: error: timeout bounds a wait, and this call does not wait
    daemon.run(self, timeout=1m)
                     ^^^^^^^^^^
  hint: a call on the running service never waits: drop the timeout
apps/std.afkd:22:5: warning: the daemon.Error? that daemon.stop returns is never used
    daemon.stop(other, wait=false, timeout=1m)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.stop(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.stop(…)
apps/std.afkd:22:36: error: timeout bounds a wait, and this call does not wait
    daemon.stop(other, wait=false, timeout=1m)
                                   ^^^^^^^^^^
  hint: drop the timeout, or wait=true
apps/std.afkd:23:5: warning: the daemon.Error? that daemon.stop returns is never used
    daemon.stop(other, timeout=5m)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.stop(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.stop(…)
apps/std.afkd:24:5: warning: the daemon.Error? that daemon.stop returns is never used
    daemon.stop(self)
    ^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.stop(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.stop(…)
apps/std.afkd:25:5: warning: the daemon.Error? that daemon.set_capacity returns is never used
    daemon.set_capacity(heavy, 33)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.set_capacity(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.set_capacity(…)
apps/std.afkd:25:32: error: capacity must be 0 to 32, not 33
    daemon.set_capacity(heavy, 33)
                               ^^
apps/std.afkd:26:5: warning: the daemon.Error? that daemon.set_capacity returns is never used
    daemon.set_capacity(heavy, -1)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.set_capacity(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.set_capacity(…)
apps/std.afkd:26:32: error: capacity must be 0 to 32, not -1
    daemon.set_capacity(heavy, -1)
                               ^^
apps/std.afkd:27:5: warning: the daemon.Error? that daemon.set_capacity returns is never used
    daemon.set_capacity(heavy, MAX)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.set_capacity(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.set_capacity(…)
apps/std.afkd:27:32: error: capacity must be 0 to 32, not 40
    daemon.set_capacity(heavy, MAX)
                               ^^^
apps/std.afkd:28:5: warning: the daemon.Error? that daemon.set_capacity returns is never used
    daemon.set_capacity(heavy, 0)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.set_capacity(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.set_capacity(…)
apps/std.afkd:29:5: warning: the daemon.Error? that daemon.set_capacity returns is never used
    daemon.set_capacity(heavy, 32)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.set_capacity(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.set_capacity(…)
apps/std.afkd:30:18: error: max must be at least 1, not 0
    parallel(max=0) {
                 ^
  hint: give max 1 or more, or drop it to start every branch at once
apps/std.afkd:33:18: error: max must be at least 1, not 0
    parallel(max=NONE) {
                 ^^^^
  hint: give max 1 or more, or drop it to start every branch at once
apps/std.afkd:39:5: warning: the fs.Error? that fs.make_dir returns is never used
    fs.make_dir("cache/日本", parents=yes)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := fs.make_dir(…) then if err != nil { fail(err.message) }, or drop it with _ = fs.make_dir(…)
apps/std.afkd:39:37: error: unknown name "yes"
    fs.make_dir("cache/日本", parents=yes)
                                      ^^^
  note: std functions take no bare enum words
  hint: did you mean "true"?
apps/std.afkd:40:12: error: plugin kanban has no action "archive"
    kanban.archive("Review", at=.top)
           ^^^^^^^
  hint: its actions are add_label, add_member, comment or move_to
"#,
    );
}

#[test]
fn a_plugin_action_binds_against_its_manifest() {
    // `@test/kanban` declares `move_to(card: kanban.Card, list: string, ~at: top|bottom = top)`
    // and `comment(card: kanban.Card, text: string)`, each returning a kanban.Error?, nil when it worked; an
    // action it does not declare is an error. `at` is an enum of its words, written `.top`.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core"
import "@test/kanban"

develop :: service(kanban) {
  board     "https://kanban.example/b/1"
  api_key   "k"
  token     "t"
  pick_from "Up for Grabs"
  on_claim(card: kanban.Card) {
    kanban.move_to(card, "In Progress — 進行中 ✓", at=.top)
    kanban.move_to(card, "Doing", at="bottom")
    kanban.archive(card, "anything", at=whatever)
    kanban.move_to("Review — 査読")
    kanban.move_to(card, "x", colour=red)
    kanban.move_to(card, crad)
    kanban.move_to(card, "x", at="middle")
    kanban.move_to(card, "x", at=tpo)
    kanban.move_to(card, list="x")
    r := kanban.comment(card, "landed ✓\nsecond line `$(id)`")
    $ echo #{r == nil} #{r.message}
  }
  on_run(run: core.Run, card: kanban.Card) {
    kanban.move_to(run, "x")
    $ make
  }
}

reviews :: service(kanban.pr) {
  repo "acme/web"
  on_merged(run: core.Run, pr: kanban.Pull_Request, outcome: core.Outcome) {
    kanban.move_to(pr, "Review — 査読")
  }
  on_run(run: core.Run, pr: kanban.Pull_Request) {
    $ make
  }
}
"##,
    )]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"daemon.afkd:10:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, "In Progress — 進行中 ✓", at=.top)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:11:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, "Doing", at="bottom")
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:11:38: error: expected enum { top, bottom }, found string
    kanban.move_to(card, "Doing", at="bottom")
                                     ^^^^^^^^
  note: parameter at of kanban.move_to takes an enum { top, bottom }
  hint: write .bottom
daemon.afkd:12:12: error: plugin kanban has no action "archive"
    kanban.archive(card, "anything", at=whatever)
           ^^^^^^^
  hint: its actions are add_label, add_member, comment or move_to
daemon.afkd:13:5: error: missing argument list of kanban.move_to
    kanban.move_to("Review — 査読")
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
daemon.afkd:13:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to("Review — 査読")
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:13:20: error: a kanban.Card cannot be built from a literal
    kanban.move_to("Review — 査読")
                   ^^^^^^^^^^^^^^^
  hint: a handle comes from a slot parameter or a plugin action
daemon.afkd:14:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, "x", colour=red)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:14:31: error: kanban.move_to has no parameter "colour"
    kanban.move_to(card, "x", colour=red)
                              ^^^^^^
  hint: its parameters are card, list and at
daemon.afkd:15:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, crad)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:15:26: error: unknown name "crad"
    kanban.move_to(card, crad)
                         ^^^^
  note: only an enum parameter of a plugin action takes a bare word
  hint: did you mean "card" (daemon.afkd:9)?
daemon.afkd:16:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, "x", at="middle")
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:16:34: error: expected enum { top, bottom }, found string
    kanban.move_to(card, "x", at="middle")
                                 ^^^^^^^^
  note: parameter at of kanban.move_to takes an enum { top, bottom }
  hint: an enum value is one of .top or .bottom
daemon.afkd:17:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, "x", at=tpo)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:17:34: error: unknown name "tpo"
    kanban.move_to(card, "x", at=tpo)
                                 ^^^
  note: an enum value is written with a leading dot
  hint: did you mean .top?
daemon.afkd:18:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, list="x")
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:18:26: error: list is positional
    kanban.move_to(card, list="x")
                         ^^^^
  hint: pass it without the name: "x"
daemon.afkd:20:26: error: cannot read .message of a kanban.Error?, which may be nil
    $ echo #{r == nil} #{r.message}
                         ^^^^^^^^^
  hint: check it first: if r != nil { … r.message … }
daemon.afkd:23:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(run, "x")
    ^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:23:20: error: expected kanban.Card, found core.Run
    kanban.move_to(run, "x")
                   ^^^
  note: parameter card of kanban.move_to takes a kanban.Card
  note: "run" is a core.Run, declared here (daemon.afkd:22)
daemon.afkd:31:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(pr, "Review — 査読")
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:31:20: error: expected kanban.Card, found kanban.Pull_Request
    kanban.move_to(pr, "Review — 査読")
                   ^^
  note: parameter card of kanban.move_to takes a kanban.Card
  note: "pr" is a kanban.Pull_Request, declared here (daemon.afkd:30)
"##,
    );
}

#[test]
fn plugins_expose_no_values() {
    // §16.3: a plugin's member read as a value is an error wherever it is read, in a
    // service of the plugin's own kind or not. Passed for an action parameter with a
    // manifest default, it names the default to fall back on; anywhere else it says to
    // pass the data in. A plugin with no schema has no values either.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core"; import "core:schedule"
import "@test/kanban"
import "@acme/ghost"

develop :: service(kanban) {
  board     "https://kanban.example/b/1"
  api_key   "k"
  token     "t"
  pick_from kanban.me
  on_claim(card: kanban.Card) {
    kanban.add_member(card, kanban.me)
    kanban.add_member(card, (kanban.me))
    kanban.move_to(card, "In Progress — 進行中 ✓", at=(kanban.bottom))
    kanban.move_to(card, kanban.me)
    kanban.add_member(card)
    kanban.add_member(card, "me")
  }
  on_run(run: core.Run, card: kanban.Card) {
    $ make
  }
}

nightly :: service(interval) {
  every 1h
  on_run(run: core.Run) {
    $ echo #{kanban.me} #{ghost.me}
    kanban.comment(card_of(run), "by #{kanban.me}\nsecond line ✓")
  }
}

card_of :: proc(run: core.Run) -> kanban.Card {
  return kanban.me
}
"##,
    )]);
    let installed = [
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@acme/ghost"),
    ];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"daemon.afkd:3:1: error: plugin "@acme/ghost" has no proto 2 manifest
import "@acme/ghost"
^^^^^^^^^^^^^^^^^^^^
  note: a v2 config reads a plugin's kinds and actions from its proto 2 manifest
  hint: `afkd update @acme/ghost` once its author ships one
daemon.afkd:9:13: error: plugin kanban has no value "me": plugins expose no values
  pick_from kanban.me
            ^^^^^^^^^
  hint: pass it in yourself: a constant of your own, or env.get("KANBAN_ME")
daemon.afkd:11:5: warning: the kanban.Error? that kanban.add_member returns is never used
    kanban.add_member(card, kanban.me)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.add_member(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.add_member(…)
daemon.afkd:11:29: error: plugin kanban has no value "me": plugins expose no values
    kanban.add_member(card, kanban.me)
                            ^^^^^^^^^
  hint: leave the argument out: member defaults to "me"
daemon.afkd:12:5: warning: the kanban.Error? that kanban.add_member returns is never used
    kanban.add_member(card, (kanban.me))
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.add_member(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.add_member(…)
daemon.afkd:12:30: error: plugin kanban has no value "me": plugins expose no values
    kanban.add_member(card, (kanban.me))
                             ^^^^^^^^^
  hint: leave the argument out: member defaults to "me"
daemon.afkd:13:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, "In Progress — 進行中 ✓", at=(kanban.bottom))
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:13:53: error: plugin kanban has no value "bottom": plugins expose no values
    kanban.move_to(card, "In Progress — 進行中 ✓", at=(kanban.bottom))
                                                       ^^^^^^^^^^^^^
  hint: leave the argument out: at defaults to .top
daemon.afkd:14:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, kanban.me)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:14:26: error: plugin kanban has no value "me": plugins expose no values
    kanban.move_to(card, kanban.me)
                         ^^^^^^^^^
  hint: pass it in yourself: a constant of your own, or env.get("KANBAN_ME")
daemon.afkd:15:5: warning: the kanban.Error? that kanban.add_member returns is never used
    kanban.add_member(card)
    ^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.add_member(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.add_member(…)
daemon.afkd:16:5: warning: the kanban.Error? that kanban.add_member returns is never used
    kanban.add_member(card, "me")
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.add_member(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.add_member(…)
daemon.afkd:26:14: error: plugin kanban has no value "me": plugins expose no values
    $ echo #{kanban.me} #{ghost.me}
             ^^^^^^^^^
  hint: pass it in yourself: a constant of your own, or env.get("KANBAN_ME")
daemon.afkd:26:27: error: plugin ghost has no value "me": plugins expose no values
    $ echo #{kanban.me} #{ghost.me}
                          ^^^^^^^^
  hint: pass it in yourself: a constant of your own, or env.get("GHOST_ME")
daemon.afkd:27:5: warning: the kanban.Error? that kanban.comment returns is never used
    kanban.comment(card_of(run), "by #{kanban.me}\nsecond line ✓")
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.comment(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.comment(…)
daemon.afkd:27:40: error: plugin kanban has no value "me": plugins expose no values
    kanban.comment(card_of(run), "by #{kanban.me}\nsecond line ✓")
                                       ^^^^^^^^^
  hint: pass it in yourself: a constant of your own, or env.get("KANBAN_ME")
daemon.afkd:32:10: error: plugin kanban has no value "me": plugins expose no values
  return kanban.me
         ^^^^^^^^^
  hint: pass it in yourself: a constant of your own, or env.get("KANBAN_ME")
"##,
    );
}

#[test]
fn sh_takes_a_list_of_strings() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/argv.afkd",
            r##"import "core"

stop :: proc(name: string, argv: list[string]) -> bool {
  r := sh(["docker", "stop", name])
  _ = sh(argv, timeout=1h, capture=false, cwd="/srv/日本", env={K: "v ü"})
  _ = sh(["printf", "[%s]\n", "a b", "$HOME", ";ls", "--name=#{name}"], detached=true)
  _ = sh((["make", "lint — 日本"]), timeout=30m)
  _ = sh("pnpm build 2>&1 | tee build.log", timeout=30m)
  return r.ok
}
"##,
        ),
    ]);
    assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn sh_command_errors() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/argv.afkd",
            r##"import "core"

bad :: proc(ints: list[int], maybe: string?) {
  _ = sh([])
  _ = sh(([]), timeout=1m)
  _ = sh(["a", 1])
  _ = sh(3)
  _ = sh(ints)
  _ = sh(maybe)
  _ = sh({K: "v"})
  _ = sh(["./server", "--port", "8788"], detached=true, timeout=1m)
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"apps/argv.afkd:4:10: error: the command list is empty
  _ = sh([])
         ^^
  hint: name the program as its first item, as in sh([ "make", "test" ])
apps/argv.afkd:5:10: error: the command list is empty
  _ = sh(([]), timeout=1m)
         ^^^^
  hint: name the program as its first item, as in sh([ "make", "test" ])
apps/argv.afkd:6:16: error: expected string, found int
  _ = sh(["a", 1])
               ^
  hint: write "1"
apps/argv.afkd:7:10: error: expected a string or a list[string], found int
  _ = sh(3)
         ^
apps/argv.afkd:8:10: error: expected a string or a list[string], found list[int]
  _ = sh(ints)
         ^^^^
apps/argv.afkd:9:10: error: expected a string or a list[string], found string?
  _ = sh(maybe)
         ^^^^^
  hint: maybe may be nil: check it first with if maybe != nil { … }, or give a fallback: maybe ?? …
apps/argv.afkd:10:10: error: expected a string or a list[string], found map[string]
  _ = sh({K: "v"})
         ^^^^^^^^
apps/argv.afkd:11:57: error: detached=true cannot take a timeout
  _ = sh(["./server", "--port", "8788"], detached=true, timeout=1m)
                                                        ^^^^^^^^^^
  hint: drop the timeout, or set detached=false
"##,
    );
}

#[test]
fn sh_list_duplicates_std_like_the_string_form() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/argv.afkd",
            r##"import "core"

tidy :: proc(dir: string, a: string, b: string, prog: string) {
  _ = sh(["git", "fetch", "origin", "master"])
  _ = sh(["rm", "-rf", dir])
  _ = sh(["mkdir", "-p", "日本"])
  _ = sh(["git", "merge-base", "--is-ancestor", a, b])
  _ = sh(["rm", "$X/*.ok"])
  _ = sh(["rm", "#{dir}/x"])
  _ = sh(["git fetch"])
  _ = sh(["echo", "git", "fetch"])
  _ = sh([prog, "fetch"])
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"apps/argv.afkd:4:10: warning: this sh command duplicates git.fetch
  _ = sh(["git", "fetch", "origin", "master"])
         ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: call git.fetch(…), which needs no shell
apps/argv.afkd:5:10: warning: this sh command duplicates fs.remove_dir
  _ = sh(["rm", "-rf", dir])
         ^^^^^^^^^^^^^^^^^^
  hint: call fs.remove_dir(…), which needs no shell
apps/argv.afkd:6:10: warning: this sh command duplicates fs.make_dir
  _ = sh(["mkdir", "-p", "日本"])
         ^^^^^^^^^^^^^^^^^^^^^^^
  hint: call fs.make_dir(…), which needs no shell
apps/argv.afkd:7:10: warning: this sh command duplicates git.is_merged
  _ = sh(["git", "merge-base", "--is-ancestor", a, b])
         ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: call git.is_merged(…), which needs no shell
apps/argv.afkd:8:10: warning: this sh command duplicates fs.remove_file
  _ = sh(["rm", "$X/*.ok"])
         ^^^^^^^^^^^^^^^^^
  hint: call fs.remove_file(…), which needs no shell
apps/argv.afkd:9:10: warning: this sh command duplicates fs.remove_file
  _ = sh(["rm", "#{dir}/x"])
         ^^^^^^^^^^^^^^^^^^
  hint: call fs.remove_file(…), which needs no shell
"##,
    );
}
