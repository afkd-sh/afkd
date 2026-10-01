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
    r##"

retry :: proc(cmd: string, tries := 3, ~pause: duration = 5s) -> bool {
  for _ in 0..<tries {
    if sh(cmd).ok { return true }
    sleep(pause)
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
            r##"

LIMIT :: 3
critic :: agent(claude) { model "opus" }
heavy :: queue { slots 1 }

calls :: proc() {
  text := fs.reed("plan.md")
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
        r#"apps/callees.afkd:8:14: error: std namespace fs has no member "reed"
  text := fs.reed("plan.md")
             ^^^^
  hint: did you mean "read"?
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
apps/callees.afkd:12:3: error: queue "heavy" is not callable
  heavy()
  ^^^^^
  note: only procs, prelude functions, std functions and plugin actions are called
apps/callees.afkd:14:3: error: local "n" is not callable
  n()
  ^
  note: only procs, prelude functions, std functions and plugin actions are called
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
            r##"

calls :: proc() {
  ok := false
  sh("cargo test", timout=5m)
  deploy()
  deploy("staging")
  ok = git.is_merged("HEAD")
  sh("ls", cwd=".", cwd="/tmp")
  ok = retry("cargo test", cmd="cargo build")
  ok = retry(cmd="cargo test")
  sh("cargo test", 5m)
  sh(cwd="/tmp", "ls")
  text := fs.read("a.md", "b.md")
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
        r#"apps/args.afkd:5:20: error: sh has no parameter "timout"
  sh("cargo test", timout=5m)
                   ^^^^^^
  hint: did you mean "timeout"?
apps/args.afkd:6:3: error: missing arguments target and version of deploy
  deploy()
  ^^^^^^^^
apps/args.afkd:7:3: error: missing argument version of deploy
  deploy("staging")
  ^^^^^^^^^^^^^^^^^
apps/args.afkd:8:8: error: missing argument into of git.is_merged
  ok = git.is_merged("HEAD")
       ^^^^^^^^^^^^^^^^^^^^^
apps/args.afkd:9:21: error: cwd is passed twice
  sh("ls", cwd=".", cwd="/tmp")
                    ^^^
  note: the first is here (apps/args.afkd:9)
apps/args.afkd:10:28: error: cmd is passed twice
  ok = retry("cargo test", cmd="cargo build")
                           ^^^
  note: the first is here (apps/args.afkd:10)
apps/args.afkd:11:14: error: cmd is positional: pass it without the name
  ok = retry(cmd="cargo test")
             ^^^
apps/args.afkd:12:20: error: timeout is named-only: pass it as timeout=…
  sh("cargo test", 5m)
                   ^^
apps/args.afkd:13:18: error: a positional argument cannot follow a named one
  sh(cwd="/tmp", "ls")
                 ^^^^
apps/args.afkd:14:27: error: fs.read takes 1 positional argument
  text := fs.read("a.md", "b.md")
                          ^^^^^^
apps/args.afkd:15:14: error: expected string, found int
  ok = retry(5)
             ^
  note: parameter cmd of retry is declared here (apps/procs.afkd:3)
"#,
    );
}

#[test]
fn std_functions_add_their_own_rules() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/std.afkd",
            r##"
import "@test/kanban"

MAX  :: 40
NONE :: 0

heavy :: queue { slots 1 }

other :: service(manual) {
  on_run(run: afkd.Run) {
    $ echo other
  }
}

develop :: service(manual) {
  on_run(run: afkd.Run) {
    sh("./server --port 8788", detached=true, timeout=1m)
    daemon.start(self)
    daemon.stop(self, wait=true)
    daemon.restart(develop, wait=true)
    daemon.run(self, timeout=1m)
    daemon.stop(other, wait=false, timeout=1m)
    daemon.stop(other, timeout=5m)
    daemon.stop(self)
    daemon.set_slots(heavy, 33)
    daemon.set_slots(heavy, -1)
    daemon.set_slots(heavy, MAX)
    daemon.set_slots(heavy, 0)
    daemon.set_slots(heavy, 32)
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
    kanban.archive("Review", at=top)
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
        r#"apps/std.afkd:17:47: error: detached=true cannot take a timeout
    sh("./server --port 8788", detached=true, timeout=1m)
                                              ^^^^^^^^^^
apps/std.afkd:18:18: error: a service cannot start itself: it is already running
    daemon.start(self)
                 ^^^^
apps/std.afkd:19:23: error: a service cannot wait on itself
    daemon.stop(self, wait=true)
                      ^^^^^^^^^
apps/std.afkd:20:29: error: a service cannot wait on itself
    daemon.restart(develop, wait=true)
                            ^^^^^^^^^
apps/std.afkd:21:22: error: timeout bounds a wait, and this call does not wait
    daemon.run(self, timeout=1m)
                     ^^^^^^^^^^
  hint: a call on the running service never waits: drop the timeout
apps/std.afkd:22:36: error: timeout bounds a wait, and this call does not wait
    daemon.stop(other, wait=false, timeout=1m)
                                   ^^^^^^^^^^
  hint: drop the timeout, or wait=true
apps/std.afkd:25:29: error: slots must be 0 to 32, not 33
    daemon.set_slots(heavy, 33)
                            ^^
apps/std.afkd:26:29: error: slots must be 0 to 32, not -1
    daemon.set_slots(heavy, -1)
                            ^^
apps/std.afkd:27:29: error: slots must be 0 to 32, not 40
    daemon.set_slots(heavy, MAX)
                            ^^^
apps/std.afkd:30:18: error: max must be at least 1, not 0
    parallel(max=0) {
                 ^
apps/std.afkd:33:18: error: max must be at least 1, not 0
    parallel(max=NONE) {
                 ^^^^
apps/std.afkd:39:37: error: unknown name "yes"
    fs.make_dir("cache/日本", parents=yes)
                                      ^^^
  note: std functions take no bare enum words
"#,
    );
}

#[test]
fn a_plugin_action_binds_against_its_manifest() {
    // `@test/kanban` declares `move_to(card: kanban.Card, list: string, ~at: top|bottom = top)`
    // and `comment(card: kanban.Card, text: string)`, each returning an afkd.Result; an
    // action it does not declare stays open.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"
import "@test/kanban"

develop :: service(kanban) {
  board     "https://kanban.example/b/1"
  api_key   "k"
  token     "t"
  pick_from "Up for Grabs"
  on_claim(run: afkd.Run, card: kanban.Card) {
    kanban.move_to(card, "In Progress — 進行中 ✓", at=top)
    kanban.move_to(card, "Doing", at="bottom")
    kanban.archive(card, "anything", at=whatever)
    kanban.move_to(run, "x")
    kanban.move_to("Review — 査読")
    kanban.move_to(card, "x", colour=red)
    kanban.move_to(card, crad)
    kanban.move_to(card, "x", at="middle")
    kanban.move_to(card, "x", at=tpo)
    kanban.move_to(card, list="x")
    r := kanban.comment(card, "landed ✓\nsecond line `$(id)`")
    $ echo #{r.ok} #{r.code}
  }
  on_run(run: afkd.Run, card: kanban.Card) {
    $ make
  }
}

reviews :: service(kanban.pr) {
  repo "acme/web"
  on_merged(run: afkd.Run, pr: kanban.Pull_Request, outcome: afkd.Outcome) {
    kanban.move_to(pr, "Review — 査読")
  }
  on_run(run: afkd.Run, pr: kanban.Pull_Request) {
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
        r##"daemon.afkd:13:20: error: expected kanban.Card, found afkd.Run
    kanban.move_to(run, "x")
                   ^^^
daemon.afkd:14:5: error: missing argument list of kanban.move_to
    kanban.move_to("Review — 査読")
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
daemon.afkd:14:20: error: a kanban.Card cannot be built from a literal
    kanban.move_to("Review — 査読")
                   ^^^^^^^^^^^^^^^
  hint: a handle comes from a slot parameter or a plugin action
daemon.afkd:15:31: error: kanban.move_to has no parameter "colour"
    kanban.move_to(card, "x", colour=red)
                              ^^^^^^
daemon.afkd:16:26: error: unknown name "crad"
    kanban.move_to(card, crad)
                         ^^^^
  note: only an enum parameter of a plugin action takes a bare word
daemon.afkd:17:34: error: "middle" is not one of "bottom" | "top"
    kanban.move_to(card, "x", at="middle")
                                 ^^^^^^^^
daemon.afkd:18:34: error: at has no value "tpo"
    kanban.move_to(card, "x", at=tpo)
                                 ^^^
  hint: did you mean "top"?
  note: at takes bottom or top
daemon.afkd:19:26: error: list is positional: pass it without the name
    kanban.move_to(card, list="x")
                         ^^^^
daemon.afkd:21:24: error: afkd.Result has no field "code"
    $ echo #{r.ok} #{r.code}
                       ^^^^
  note: code is a field of afkd.Process_Result, which sh and git.fetch return
daemon.afkd:31:20: error: expected kanban.Card, found kanban.Pull_Request
    kanban.move_to(pr, "Review — 査読")
                   ^^
"##,
    );
}
