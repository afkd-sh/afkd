//! `with` and `parallel` through the type checker (lang-v2 §7.7, §15): every §18.2
//! "Scopes" check, each as the full §18.1 text a user reads.

mod support;

use support::{assert_typecheck, config_dir, provider};

/// The main file of a tree whose package `afkd` holds the files under test.
const MAIN: (&str, &str) = ("main.afkd", "package main\nimport \"afkd\"\n");

#[test]
fn with_takes_a_scope_and_only_with_does() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/with.afkd",
            r##"package afkd

jail :: sandbox { network none }

scoped :: proc() {
  with 3 {
    $ true
  }
  with sh("make") {
    $ true
  }
  git.worktree("origin/master")
  wt := git.worktree("origin/master")
  with (sandbox(jail)) {
    with env.vars({ DEPLOY_ENV: "staging" }) {
      $ ./deploy.sh
    }
  }
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"afkd/with.afkd:6:8: error: with takes a scope, found int
  with 3 {
       ^
afkd/with.afkd:9:8: error: with takes a scope, found result
  with sh("make") {
       ^^^^^^^^^^
afkd/with.afkd:12:3: error: a scope is valid only directly after with
  git.worktree("origin/master")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: enter it: with git.worktree("origin/master") { … }
afkd/with.afkd:13:9: error: a scope is valid only directly after with
  wt := git.worktree("origin/master")
        ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: enter it: with git.worktree("origin/master") { … }
"#,
    );
}

#[test]
fn a_parallel_branch_assigns_only_its_own_locals() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/parallel.afkd",
            r##"package afkd

fanout :: proc(xs: list[string], total: int) {
  count := 0
  m := { done: 0 }
  parallel {
    count = 1
    m.done = 2
    {
      mine := 3
      mine = 4
    }
    total += 1
  }
  parallel(max=2) for x in xs {
    count += 1
    n := len(x)
    n = 0
  }
  count = 5
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"afkd/parallel.afkd:7:5: error: a parallel branch cannot assign count, declared outside it
    count = 1
    ^^^^^
  note: count is declared here (afkd/parallel.afkd:4)
  hint: declare a local in the branch with :=, or assign after the parallel
afkd/parallel.afkd:8:5: error: a parallel branch cannot assign m, declared outside it
    m.done = 2
    ^^^^^^
  note: m is declared here (afkd/parallel.afkd:5)
  hint: declare a local in the branch with :=, or assign after the parallel
afkd/parallel.afkd:13:5: error: a parallel branch cannot assign total, declared outside it
    total += 1
    ^^^^^
  note: total is declared here (afkd/parallel.afkd:3)
  hint: declare a local in the branch with :=, or assign after the parallel
afkd/parallel.afkd:16:5: error: a parallel branch cannot assign count, declared outside it
    count += 1
    ^^^^^
  note: count is declared here (afkd/parallel.afkd:4)
  hint: declare a local in the branch with :=, or assign after the parallel
"#,
    );
}

#[test]
fn return_and_break_stay_inside_a_branch() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/leave.afkd",
            r##"package afkd

early :: proc(xs: list[string]) {
  for x in xs {
    parallel {
      break
      return
    }
  }
  parallel for x in xs {
    for y in xs {
      if y == x { break }
    }
    break
  }
  break
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"afkd/leave.afkd:6:7: error: break cannot leave a parallel branch
      break
      ^^^^^
afkd/leave.afkd:7:7: error: return cannot leave a parallel branch
      return
      ^^^^^^
afkd/leave.afkd:14:5: error: break cannot leave a parallel branch
    break
    ^^^^^
afkd/leave.afkd:16:3: error: break outside a for
  break
  ^^^^^
"#,
    );
}

#[test]
fn every_slot_wrapped_in_one_scope_belongs_in_the_service() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/slots.afkd",
            r##"package afkd
import "@test/kanban"

jail  :: sandbox { network none }
cage  :: sandbox { network host }

wrapped :: service(manual) {
  on_start() {
    with sandbox(jail) {
      $ make setup
    }
  }
  on_run() {
    with sandbox(jail) {
      $ make
    }
  }
}

overlaid :: service(kanban) {
  board "b"; api_key "k"; token "t"; pick_from "Up for Grabs"
  on_start() {
    with env.vars({ LOG: "debug", MODE: "日本" }) {
      $ make setup
    }
  }
  on_run() {
    with env.vars({ LOG: "debug", MODE: "日本" }) {
      $ make
    }
  }
  on_done() {
    with env.vars({ LOG: "debug", MODE: "日本" }) {
      $ make report
    }
  }
}

partial :: service(manual) {
  on_start() {
    $ make setup
  }
  on_run() {
    with sandbox(jail) {
      $ make
    }
  }
}

different :: service(manual) {
  on_start() {
    with sandbox(jail) {
      $ make setup
    }
  }
  on_run() {
    with sandbox(cage) {
      $ make
    }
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
        r#"afkd/slots.afkd:7:1: error: every slot of service "wrapped" runs inside the same sandbox(jail)
wrapped :: service(manual) {
^^^^^^^
  hint: use the service's sandbox setting, which applies the sandbox to every slot
afkd/slots.afkd:20:1: error: every slot of service "overlaid" runs inside the same env.vars({ LOG: "debug", MODE: "日本" })
overlaid :: service(kanban) {
^^^^^^^^
  hint: use the service's env setting, which applies the env overlay to every slot
"#,
    );
}
