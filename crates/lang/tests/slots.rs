//! Slots take parameters (lang-v2 §12.6, §14.7, amendment §11): every slot is written
//! with parentheses, the base service's `on_start()` and `on_stop()` take nothing, the
//! trigger kind gives its run slots their parameters and types, there is no `run`
//! namespace, `self` is lexical, and `session` is `none | per_claim | shared`. Each
//! load error is a golden of the full §18.1 text a user reads.

mod support;

use afkd_lang::ir::SettingValue;
use afkd_lang::{InstalledPlugin, Value};
use support::{assert_typecheck, build_ir, config_dir, provider};

/// The kanban tracker's settings, which every `service(kanban)` below needs.
const BOARD: &str =
    r#"board "https://kanban.example/b/1"; api_key "k"; token "t"; pick_from "Up for Grabs""#;

/// A tree whose `daemon.afkd` is `src`, with `@test/kanban` installed.
fn tree(src: &str) -> (tempfile::TempDir, Vec<InstalledPlugin>) {
    let dir = config_dir(&[("daemon.afkd", &src.replace("BOARD", BOARD))]);
    let installed = vec![provider(dir.path(), "@test/kanban")];
    (dir, installed)
}

#[track_caller]
fn assert_slots(src: &str, expected: &str) {
    let (dir, installed) = tree(src);
    assert_typecheck(dir.path(), &installed, &[], expected);
}

#[test]
fn a_slot_without_parentheses_is_an_error() {
    // The hint writes every parameter the kind passes; the body is still checked, and
    // the parameters it reads do not report again.
    assert_slots(
        r##"package main
import "@test/kanban"

nightly :: service(daily) {
  at [ "09:00" ]
  on_start {
    $ ./warm-cache.sh
  }
  on_run {
    $ echo "#{run.id}"
  }
}

cards :: service(kanban) {
  BOARD
  on_done {
    kanban.comment(card, "landed in #{outcome.duration} ✓")
  }
  on_run() { }
}

plain :: service(manual) {
  env(run) { }
  on_run() { }
}
"##,
        r##"daemon.afkd:6:3: error: slot "on_start" needs parentheses
  on_start {
  ^^^^^^^^
  hint: write on_start() { … }
daemon.afkd:9:3: error: slot "on_run" needs parentheses
  on_run {
  ^^^^^^
  hint: write on_run(run) { … }
daemon.afkd:16:3: error: slot "on_done" needs parentheses
  on_done {
  ^^^^^^^
  hint: write on_done(run, card, outcome) { … }
daemon.afkd:23:6: error: "env" is not a code slot: only a slot takes parameters
  env(run) { }
     ^^^^^
"##,
    );
}

#[test]
fn a_written_slot_parameter_type_must_match_the_kind() {
    assert_slots(
        r##"package main
import "@test/kanban"

nightly :: service(daily) {
  at [ "09:00" ]
  on_run(run: string) { }
}

cards :: service(kanban) {
  BOARD
  on_claim(run, card: kanban.Pull_Request) { }
  on_done(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) { }
  on_run(run: afkd.Run, card: kanban.Card) { }
}

watch :: service(fswatch) {
  paths [ "src" ]
  on_run(run, changes: list[int]) { }
}

hook :: service(webhook) {
  secret "0123456789abcdef0123456789abcdef"
  on_run(run: afkd.Run, request: afkd.Webhook_Request) { }
}

typo :: service(manual) {
  on_run(run: afkd.Rn) { }
  on_stop() { }
}

elsewhere :: service(manual) {
  on_run(run: board.Card) { }
}
"##,
        r##"daemon.afkd:27:15: error: unknown type "afkd.Rn"
  on_run(run: afkd.Rn) { }
              ^^^^^^^
  hint: did you mean "afkd.Run"?
daemon.afkd:32:15: error: unknown type "board.Card"
  on_run(run: board.Card) { }
              ^^^^^^^^^^
  hint: a qualified type is afkd.<Type>, a handle type of a plugin this file imports, such as kanban.Card, or a struct of a package it imports, such as shared.Repo
daemon.afkd:6:15: error: parameter "run" of on_run is afkd.Run under service(daily), not string
  on_run(run: string) { }
              ^^^^^^
  hint: drop the type, or write afkd.Run
daemon.afkd:11:23: error: parameter "card" of on_claim is kanban.Card under service(kanban), not kanban.Pull_Request
  on_claim(run, card: kanban.Pull_Request) { }
                      ^^^^^^^^^^^^^^^^^^^
  hint: drop the type, or write kanban.Card
daemon.afkd:18:24: error: parameter "changes" of on_run is list[string] under service(fswatch), not list[int]
  on_run(run, changes: list[int]) { }
                       ^^^^^^^^^
  hint: drop the type, or write list[string]
"##,
    );
}

#[test]
fn a_slot_names_no_more_parameters_than_the_kind_provides() {
    assert_slots(
        r##"package main
import "@test/kanban"

nightly :: service(daily) {
  at [ "09:00" ]
  on_start(run) { }
  on_run(run, card) { }
}

cards :: service(kanban) {
  BOARD
  on_done(run, card, outcome, extra, more) { }
  on_fail(_, _, outcome) {
    $ echo "#{outcome.error}"
  }
  on_run() { }
  on_stop() { }
}
"##,
        r##"daemon.afkd:6:12: error: too many parameters: on_start gives none
  on_start(run) { }
           ^^^
  hint: on_start and on_stop are not part of a run
daemon.afkd:7:15: error: too many parameters: on_run under service(daily) gives (run: afkd.Run)
  on_run(run, card) { }
              ^^^^
daemon.afkd:12:31: error: too many parameters: on_done under service(kanban) gives (run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome)
  on_done(run, card, outcome, extra, more) { }
                              ^^^^^
"##,
    );
}

#[test]
fn there_is_no_run_namespace() {
    // Run data is a run slot's first parameter: code without one names no run, and a
    // setting or constant is read before any run.
    assert_slots(
        r##"package main
import "@test/kanban"

SCRATCH :: "#{run.scratch_dir}/cache"

stamp :: proc() {
  $ touch #{run.scratch_dir}/started
}

keep :: proc(run: afkd.Run) {
  $ touch #{run.scratch_dir}/kept
}

bot :: agent(claude) {
  session run.claim
}

jail :: sandbox {
  read_write [ "#{run.scratch_dir}/x" ]
}

nightly :: service(daily) {
  at       [ "09:00" ]
  work_dir "/srv/runs/#{run.id}"
  env      { CARD: run.claim, LABEL: "日本 ✓" }
  sandbox  jail
  on_run() {
    $ echo #{run.id}
  }
  on_stop() {
    keep(run)
  }
}
"##,
        r##"daemon.afkd:4:15: error: unknown name "run"
SCRATCH :: "#{run.scratch_dir}/cache"
              ^^^
  hint: settings and constants are read at load, before any run; commands see the run's scratch dir as $AFKD_SCRATCH_DIR
daemon.afkd:7:13: error: unknown name "run"
  $ touch #{run.scratch_dir}/started
            ^^^
  hint: there is no run namespace: run data is a run slot's first parameter, as in on_run(run) { … }, and a proc takes it as run: afkd.Run
daemon.afkd:15:11: error: unknown name "run"
  session run.claim
          ^^^
  hint: settings and constants are read at load, before any run; commands see the run's scratch dir as $AFKD_SCRATCH_DIR
daemon.afkd:19:19: error: unknown name "run"
  read_write [ "#{run.scratch_dir}/x" ]
                  ^^^
  hint: settings and constants are read at load, before any run; commands see the run's scratch dir as $AFKD_SCRATCH_DIR
daemon.afkd:24:25: error: unknown name "run"
  work_dir "/srv/runs/#{run.id}"
                        ^^^
  hint: settings and constants are read at load, before any run; commands see the run's scratch dir as $AFKD_SCRATCH_DIR
daemon.afkd:25:20: error: unknown name "run"
  env      { CARD: run.claim, LABEL: "日本 ✓" }
                   ^^^
  hint: settings and constants are read at load, before any run; commands see the run's scratch dir as $AFKD_SCRATCH_DIR
daemon.afkd:28:14: error: unknown name "run"
    $ echo #{run.id}
             ^^^
  hint: there is no run namespace: run data is a run slot's first parameter, as in on_run(run) { … }, and a proc takes it as run: afkd.Run
daemon.afkd:31:10: error: unknown name "run"
    keep(run)
         ^^^
  hint: there is no run namespace: run data is a run slot's first parameter, as in on_run(run) { … }, and a proc takes it as run: afkd.Run
daemon.afkd:15:11: error: session takes a bare word
  session run.claim
          ^^^^^^^^^
  note: session takes none, per_claim or shared
daemon.afkd:31:5: error: proc "keep" takes an afkd.Run, and on_stop has no run
    keep(run)
    ^^^^
  note: on_start and on_stop are not part of any run (lang-v2 §12.6)
"##,
    );
}

#[test]
fn self_is_valid_only_in_a_services_own_slots() {
    assert_slots(
        r##"package main

ME :: self

report :: proc(s: afkd.Service) {
  $ notify "#{s.name} failed"
}

stop_all :: proc() {
  daemon.stop(self)
}

nightly :: service(daily) {
  at          [ "09:00" ]
  description "#{self.name} — nightly"
  env         { NAME: self.name }
  on_run(run) {
    report(self)
    daemon.stop(self)
  }
}
"##,
        r##"daemon.afkd:3:7: error: self is valid only in a service's own slots
ME :: self
      ^^^^
  hint: name the service instead
daemon.afkd:10:15: error: self is valid only in a service's own slots
  daemon.stop(self)
              ^^^^
  hint: a proc takes the service as a parameter, such as s: afkd.Service, and the slot passes self
daemon.afkd:15:18: error: self is valid only in a service's own slots
  description "#{self.name} — nightly"
                 ^^^^
  hint: name the service instead
daemon.afkd:16:23: error: self is valid only in a service's own slots
  env         { NAME: self.name }
                      ^^^^
  hint: name the service instead
"##,
    );
}

#[test]
fn a_proc_taking_a_run_cannot_be_called_from_on_start_or_on_stop() {
    // Judged where the call is written: a proc holds a run only when it is given one.
    assert_slots(
        r##"package main

plan :: proc(run: afkd.Run, phase: string) {
  $ echo #{run.id} #{phase}
}

outer :: proc(run: afkd.Run) {
  plan(run, "計画")
}

nightly :: service(daily) {
  at [ "09:00" ]
  on_start() {
    plan(run, "start")
  }
  on_stop() {
    with git.worktree("origin/master") {
      outer(run)
    }
  }
  on_run(run) {
    plan(run, "run")
    outer(run)
  }
}
"##,
        r##"daemon.afkd:14:10: error: unknown name "run"
    plan(run, "start")
         ^^^
  hint: there is no run namespace: run data is a run slot's first parameter, as in on_run(run) { … }, and a proc takes it as run: afkd.Run
daemon.afkd:18:13: error: unknown name "run"
      outer(run)
            ^^^
  hint: there is no run namespace: run data is a run slot's first parameter, as in on_run(run) { … }, and a proc takes it as run: afkd.Run
daemon.afkd:14:5: error: proc "plan" takes an afkd.Run, and on_start has no run
    plan(run, "start")
    ^^^^
  note: on_start and on_stop are not part of any run (lang-v2 §12.6)
daemon.afkd:18:7: error: proc "outer" takes an afkd.Run, and on_stop has no run
      outer(run)
      ^^^^^
  note: on_start and on_stop are not part of any run (lang-v2 §12.6)
"##,
    );
}

#[test]
fn session_per_claim_needs_a_claiming_trigger() {
    // Reached directly from a slot or through a proc; one error per setting, at the
    // first service that reaches it.
    assert_slots(
        r##"package main
import "@test/kanban"

groomer :: agent(claude) {
  session per_claim
}

shared_bot :: agent(claude) {
  session shared
}

quiet :: agent(claude) {
  session none
}

odd :: agent(claude) {
  session "per_claim"
}

ask :: proc() {
  groomer <- "groom the card"
}

nightly :: service(daily) {
  at [ "09:00" ]
  on_run() {
    ask()
    shared_bot <- "summarise"
    quiet <- "summarise"
  }
}

hourly :: service(hourly) {
  at [ ":15" ]
  on_run() {
    groomer <- "again"
  }
}

cards :: service(kanban) {
  BOARD
  on_run(run, card) {
    ask()
    odd <- "x"
  }
}
"##,
        r##"daemon.afkd:5:11: error: session per_claim needs a trigger that claims work
  session per_claim
          ^^^^^^^^^
  note: agent "groomer" is used by service "nightly" (daemon.afkd:24), and service(daily) claims nothing
daemon.afkd:17:11: error: per_claim is a bare word here
  session "per_claim"
          ^^^^^^^^^^^
  hint: write per_claim, without quotes
"##,
    );
    // Under claiming services only, it is clean.
    assert_slots(
        r##"package main
import "@test/kanban"

groomer :: agent(claude) {
  session per_claim
}

cards :: service(kanban) {
  BOARD
  on_run(run, card) {
    groomer <- "groom #{run.id}"
  }
}
"##,
        "",
    );
}

#[test]
fn a_listed_scratch_dir_warns_that_it_is_bound_automatically() {
    // Every sandbox binds the run's scratch dir (§10.1): listing it only warns, the
    // work_dir check looks past it, and the IR drops it.
    let src = r##"package main

jail :: sandbox {
  network    loopback
  read_write [ "/srv/リポ", run.scratch_dir ]
  read_only  [ run.scratch_dir, "/usr/" ]
}

nightly :: service(daily) {
  at       [ "09:00" ]
  work_dir "/srv/リポ/app"
  sandbox  jail
  on_run(run) {
    $ ls #{run.scratch_dir}
  }
}
"##;
    assert_slots(
        src,
        r##"daemon.afkd:5:27: warning: the run's scratch dir is bound automatically
  read_write [ "/srv/リポ", run.scratch_dir ]
                            ^^^^^^^^^^^^^^^
  hint: remove it: every sandbox binds the run's scratch dir read-write
daemon.afkd:6:16: warning: the run's scratch dir is bound automatically
  read_only  [ run.scratch_dir, "/usr/" ]
               ^^^^^^^^^^^^^^^
  hint: remove it: every sandbox binds the run's scratch dir read-write
"##,
    );
    let (dir, installed) = tree(src);
    let program = build_ir(dir.path(), &installed, &[])
        .unwrap_or_else(|errors| panic!("a warning builds:\n{errors}"));
    let jail = &program.sandboxes[0].settings;
    assert_eq!(
        jail.get("read_write"),
        Some(&SettingValue::Value(Value::List(vec![Value::Str(
            "/srv/リポ".into()
        )])))
    );
    assert_eq!(
        jail.get("read_only"),
        Some(&SettingValue::Value(Value::List(vec![Value::Str(
            "/usr/".into()
        )])))
    );
}

#[test]
fn slot_parameters_take_their_types_from_the_kind() {
    // Each parameter reads as its kind's type, whether or not the slot writes it.
    assert_slots(
        r##"package main
import "@test/kanban"

watch :: service(fswatch) {
  paths [ "src", "docs/日本" ]
  on_run(run, changes) {
    for c in changes {
      $ echo #{run.id} changed #{c} in #{run.scratch_dir}
    }
  }
}

hook :: service(webhook) {
  secret "0123456789abcdef0123456789abcdef"
  on_run(run, request) {
    sig := request.headers["X-Hub ✓"] ?? ""
    if request.method == "POST" && sig != "" {
      $ deploy #{request.path} #{request.body}
    }
  }
}

cards :: service(kanban) {
  BOARD
  on_claim(run, card) {
    kanban.move_to(card, "進行中 🚧", at=top)
  }
  on_done(run, card, outcome) {
    kanban.comment(card, "landed in #{outcome.duration}: #{outcome.ok}")
    if card == card {
      $ echo #{card}
    }
    n := outcome + 1
    cost := run.cost
    why := outcome.eror
  }
  on_run(run, card) { }
}
"##,
        r##"daemon.afkd:31:16: error: cannot interpolate a kanban.Card
      $ echo #{card}
               ^^^^
  hint: interpolate one of its fields: #{card.<field>}
daemon.afkd:33:10: error: cannot apply + to afkd.Outcome and int
    n := outcome + 1
         ^^^^^^^^^^^
daemon.afkd:34:17: error: afkd.Run has no field "cost"
    cost := run.cost
                ^^^^
daemon.afkd:35:20: error: afkd.Outcome has no field "eror"
    why := outcome.eror
                   ^^^^
  hint: did you mean "error"?
"##,
    );
}
