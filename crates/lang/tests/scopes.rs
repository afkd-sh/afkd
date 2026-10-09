//! `with` and `parallel` through the type checker (lang-v2 §7.7, §15): every §18.2
//! "Scopes" check, each as the full §18.1 text a user reads.

mod support;

use support::{assert_typecheck, config_dir, provider};

/// The main file of a tree whose package `apps` holds the files under test.
const MAIN: (&str, &str) = ("daemon.afkd", "\nimport \"apps\"\n");

#[test]
fn with_takes_a_scope_and_only_with_does() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/with.afkd",
            r##"import "core:env"; import "core:git"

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
        r#"apps/with.afkd:6:8: error: with takes a core.Scope, found int
  with 3 {
       ^
  hint: with enters a scope, such as sandbox(…), git.worktree(…) or env.vars(…)
apps/with.afkd:9:8: error: with takes a core.Scope, found core.Process_Result
  with sh("make") {
       ^^^^^^^^^^
  hint: with enters a scope, such as sandbox(…), git.worktree(…) or env.vars(…)
apps/with.afkd:12:3: error: a core.Scope is valid only directly after with
  git.worktree("origin/master")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: enter it: with git.worktree("origin/master") { … }
apps/with.afkd:13:9: error: a core.Scope is valid only directly after with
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
            "apps/parallel.afkd",
            r##"

fanout :: proc(xs: list[string], total: int) {
  count := 0
  m := { done: 0 }
  parallel {
    count = 1
    m["done"] = 2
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
        r#"apps/parallel.afkd:7:5: error: a parallel branch cannot assign count, declared outside it
    count = 1
    ^^^^^
  note: count is declared here (apps/parallel.afkd:4)
  hint: declare a local in the branch with :=, or assign after the parallel
apps/parallel.afkd:8:5: error: a parallel branch cannot assign m, declared outside it
    m["done"] = 2
    ^^^^^^^^^
  note: m is declared here (apps/parallel.afkd:5)
  hint: declare a local in the branch with :=, or assign after the parallel
apps/parallel.afkd:13:5: error: a parallel branch cannot assign total, declared outside it
    total += 1
    ^^^^^
  note: total is declared here (apps/parallel.afkd:3)
  hint: declare a local in the branch with :=, or assign after the parallel
apps/parallel.afkd:16:5: error: a parallel branch cannot assign count, declared outside it
    count += 1
    ^^^^^
  note: count is declared here (apps/parallel.afkd:4)
  hint: declare a local in the branch with :=, or assign after the parallel
"#,
    );
}

#[test]
fn return_and_break_stay_inside_a_branch() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/leave.afkd",
            r##"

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
        r#"apps/leave.afkd:6:7: error: break cannot leave a parallel branch
      break
      ^^^^^
  hint: a branch ends at the end of its block; skip the rest with if
apps/leave.afkd:7:7: error: return cannot leave a parallel branch
      return
      ^^^^^^
  hint: return after the parallel
apps/leave.afkd:14:5: error: break cannot leave a parallel branch
    break
    ^^^^^
  hint: a branch ends at the end of its block; skip the rest with if
apps/leave.afkd:16:3: error: break outside a for
  break
  ^^^^^
  hint: remove it: break ends the innermost for
"#,
    );
}

#[test]
fn every_slot_wrapped_in_one_scope_belongs_in_the_service() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/slots.afkd",
            r##"import "core"; import "core:env"; import "core:manual"
import "@test/kanban"

jail  :: sandbox { network none }
cage  :: sandbox { network host }

wrapped :: service(manual) {
  on_start() {
    with sandbox(jail) {
      $ make setup
    }
  }
  on_run(run: core.Run) {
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
  on_run(run: core.Run, card: kanban.Card) {
    with env.vars({ LOG: "debug", MODE: "日本" }) {
      $ make
    }
  }
  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) {
    with env.vars({ LOG: "debug", MODE: "日本" }) {
      $ make report
    }
  }
}

partial :: service(manual) {
  on_start() {
    $ make setup
  }
  on_run(run: core.Run) {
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
  on_run(run: core.Run) {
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
        r#"apps/slots.afkd:7:1: error: every slot of service "wrapped" runs inside the same sandbox(jail)
wrapped :: service(manual) {
^^^^^^^
  hint: use the service's sandbox setting, which applies the sandbox to every slot
apps/slots.afkd:20:1: error: every slot of service "overlaid" runs inside the same env.vars({ LOG: "debug", MODE: "日本" })
overlaid :: service(kanban) {
^^^^^^^^
  hint: use the service's env setting, which applies the env overlay to every slot
"#,
    );
}
