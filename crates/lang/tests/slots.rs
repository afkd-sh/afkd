//! Slots take parameters (lang-v2 §12.6, §14.7, amendment §11): every slot is written
//! with parentheses, the base service's `on_start()` and `on_stop()` take nothing, a run
//! slot writes the whole typed signature its trigger kind gives, there is no `run`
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
        r##"import "core"; import "core:daily"; import "core:manual"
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
  on_run(run: core.Run, card: kanban.Card) { }
}

plain :: service(manual) {
  env(run) { }
  on_run(run: core.Run) { }
}
"##,
        r##"daemon.afkd:6:3: error: slot "on_start" needs parentheses
  on_start {
  ^^^^^^^^
  hint: write on_start() { … }
daemon.afkd:9:3: error: slot "on_run" needs parentheses
  on_run {
  ^^^^^^
  hint: write on_run(run: core.Run) { … }
daemon.afkd:16:3: error: slot "on_done" needs parentheses
  on_done {
  ^^^^^^^
  hint: write on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) { … }
daemon.afkd:17:5: warning: the kanban.Error? that kanban.comment returns is never used
    kanban.comment(card, "landed in #{outcome.duration} ✓")
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.comment(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.comment(…)
daemon.afkd:23:6: error: "env" is not a code slot: only a slot takes parameters
  env(run) { }
     ^^^^^
  hint: drop the parameters: env …
"##,
    );
}

#[test]
fn a_written_slot_parameter_type_must_match_the_kind() {
    // A type the resolver already reports as unknown is not a mismatch too.
    assert_slots(
        r##"import "core"; import "core:fswatch"; import "core:daily"; import "core:manual"; import "core:webhook"
import "@test/kanban"

nightly :: service(daily) {
  at [ "09:00" ]
  on_run(run: string) { }
}

cards :: service(kanban) {
  BOARD
  on_claim(card: kanban.Pull_Request) { }
  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) { }
  on_run(run: core.Run, card: kanban.Card) { }
}

watch :: service(fswatch) {
  paths [ "src" ]
  on_run(run: core.Run, changes: list[int]) { }
}

hook :: service(webhook) {
  secret "0123456789abcdef0123456789abcdef"
  on_run(run: core.Run, request: webhook.Request) { }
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
  hint: did you mean "core.Run"?
daemon.afkd:32:15: error: unknown type "board.Card"
  on_run(run: board.Card) { }
              ^^^^^^^^^^
  hint: a qualified type is a std package's type such as core.Run or fs.Error, a handle type of a plugin this file imports, such as kanban.Card, or a struct or enum of a package it imports, such as shared.Repo
daemon.afkd:6:15: error: parameter "run" of on_run is core.Run under service(daily), not string
  on_run(run: string) { }
              ^^^^^^
  hint: write on_run(run: core.Run)
daemon.afkd:11:18: error: parameter "card" of on_claim is kanban.Card under service(kanban), not kanban.Pull_Request
  on_claim(card: kanban.Pull_Request) { }
                 ^^^^^^^^^^^^^^^^^^^
  hint: write on_claim(card: kanban.Card)
daemon.afkd:18:34: error: parameter "changes" of on_run is list[string] under service(fswatch), not list[int]
  on_run(run: core.Run, changes: list[int]) { }
                                 ^^^^^^^^^
  hint: write on_run(run: core.Run, changes: list[string])
"##,
    );
}

#[test]
fn a_slot_names_no_more_parameters_than_the_kind_provides() {
    // `_` skips a parameter, typed like any other.
    assert_slots(
        r##"import "core"; import "core:daily"
import "@test/kanban"

nightly :: service(daily) {
  at [ "09:00" ]
  on_start(run: core.Run) { }
  on_run(run: core.Run, card: kanban.Card) { }
}

cards :: service(kanban) {
  BOARD
  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome, extra: string, more: int) { }
  on_fail(_: core.Run, _: kanban.Card, outcome: core.Outcome) {
    $ echo "#{outcome.error}"
  }
  on_run(run: core.Run, card: kanban.Card) { }
  on_stop() { }
}
"##,
        r##"daemon.afkd:6:12: error: too many parameters: on_start gives none
  on_start(run: core.Run) { }
           ^^^^^^^^^^^^^
  note: on_start and on_stop are not part of a run
  hint: write on_start()
daemon.afkd:7:25: error: too many parameters: on_run under service(daily) gives (run: core.Run)
  on_run(run: core.Run, card: kanban.Card) { }
                        ^^^^^^^^^^^^^^^^^
  hint: write on_run(run: core.Run)
daemon.afkd:12:68: error: too many parameters: on_done under service(kanban) gives (run: core.Run, card: kanban.Card, outcome: core.Outcome)
  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome, extra: string, more: int) { }
                                                                   ^^^^^^^^^^^^^
  hint: write on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome)
"##,
    );
}

#[test]
fn a_slot_writes_its_whole_signature() {
    // Every parameter its kind passes, in order, each with the kind's type, like a proc:
    // one error per slot, at its first fault, with the signature to copy. The body is
    // still checked with the kind's parameters, so what it reads does not report again.
    assert_slots(
        r##"import "core"; import "core:fswatch"; import "core:interval"; import "core:daily"; import "core:manual"; import "core:webhook"
import "@test/kanban"

tick :: service(interval) {
  every 1h
  on_run() {
    $ echo tick
  }
}

nightly :: service(daily) {
  at [ "02:30" ]
  on_run(run) {
    $ echo #{run.id} → 本番 ✓
  }
}

cards :: service(kanban) {
  BOARD
  on_claim() {
    $ echo claimed
  }
  on_done(run: core.Run) {
    $ echo done #{run.id}
  }
  on_park(run, card: kanban.Card) {
    $ echo parked #{card.title}
  }
  on_run(run: core.Run, card: kanban.Card) {
    $ echo #{card.title}
  }
}

by_hand :: service(manual) {
  on_run(run: string) {
    $ echo #{run.id}
  }
}

watch :: service(fswatch) {
  paths [ "src", "docs/日本 ノート" ]
  on_run(_, changes: list[string]) {
    for c in changes {
      $ echo changed #{c}
    }
  }
}

hook :: service(webhook) {
  secret "0123456789abcdef0123456789abcdef"
  on_run(_: core.Run, req: webhook.Request) {
    $ echo #{req.method} #{req.path}
  }
}
"##,
        r##"daemon.afkd:6:9: error: on_run under service(interval) is missing parameter "run"
  on_run() {
        ^^
  hint: write on_run(run: core.Run)
daemon.afkd:13:10: error: parameter "run" of on_run under service(daily) has no type
  on_run(run) {
         ^^^
  hint: write on_run(run: core.Run)
daemon.afkd:20:11: error: on_claim under service(kanban) is missing parameter "card"
  on_claim() {
          ^^
  hint: write on_claim(card: kanban.Card)
daemon.afkd:23:10: error: on_done under service(kanban) is missing parameters "card" and "outcome"
  on_done(run: core.Run) {
         ^^^^^^^^^^^^^^^
  hint: write on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome)
daemon.afkd:26:11: error: parameter "run" of on_park under service(kanban) has no type
  on_park(run, card: kanban.Card) {
          ^^^
  hint: write on_park(run: core.Run, card: kanban.Card, outcome: core.Outcome)
daemon.afkd:35:15: error: parameter "run" of on_run is core.Run under service(manual), not string
  on_run(run: string) {
              ^^^^^^
  hint: write on_run(run: core.Run)
daemon.afkd:42:10: error: parameter "_" of on_run under service(fswatch) has no type
  on_run(_, changes: list[string]) {
         ^
  hint: write on_run(run: core.Run, changes: list[string])
"##,
    );
}

#[test]
fn there_is_no_run_namespace() {
    // Run data is a run slot's first parameter: code without one names no run, and a
    // setting or constant is read before any run.
    assert_slots(
        r##"import "core"; import "core:daily"; import "vendor:claude"
import "@test/kanban"

SCRATCH :: "#{run.scratch_dir}/cache"

stamp :: proc() {
  $ touch #{run.scratch_dir}/started
}

keep :: proc(run: core.Run) {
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
  on_run(run: core.Run) {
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
  hint: there is no run namespace: run data is a run slot's first parameter, as in on_run(run: core.Run) { … }, and a proc takes it as run: core.Run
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
daemon.afkd:31:10: error: unknown name "run"
    keep(run)
         ^^^
  hint: there is no run namespace: run data is a run slot's first parameter, as in on_run(run: core.Run) { … }, and a proc takes it as run: core.Run
daemon.afkd:15:11: error: session takes a bare word
  session run.claim
          ^^^^^^^^^
  hint: write one of none, per_claim or shared
daemon.afkd:31:5: error: proc "keep" takes a core.Run, and on_stop has no run
    keep(run)
    ^^^^
  note: on_start, on_stop and a hook run before the run, such as on_claim, are not part of any run (lang-v2 §12.6)
  hint: call it from a run slot, such as on_run
"##,
    );
}

#[test]
fn self_is_valid_only_in_a_services_own_slots() {
    assert_slots(
        r##"import "core"; import "core:daemon"; import "core:daily"

ME :: self

report :: proc(s: core.Service) {
  $ notify "#{s.name} failed"
}

stop_all :: proc() {
  daemon.stop(self)
}

nightly :: service(daily) {
  at          [ "09:00" ]
  description "#{self.name} — nightly"
  env         { NAME: self.name }
  on_run(run: core.Run) {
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
  hint: a proc takes the service as a parameter, such as s: core.Service, and the slot passes self
daemon.afkd:15:18: error: self is valid only in a service's own slots
  description "#{self.name} — nightly"
                 ^^^^
  hint: name the service instead
daemon.afkd:16:23: error: self is valid only in a service's own slots
  env         { NAME: self.name }
                      ^^^^
  hint: name the service instead
daemon.afkd:10:3: warning: the daemon.Error? that daemon.stop returns is never used
  daemon.stop(self)
  ^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.stop(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.stop(…)
daemon.afkd:19:5: warning: the daemon.Error? that daemon.stop returns is never used
    daemon.stop(self)
    ^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.stop(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.stop(…)
"##,
    );
}

#[test]
fn a_proc_taking_a_run_cannot_be_called_from_on_start_on_stop_or_on_claim() {
    // Judged where the call is written: a proc holds a run only when it is given one.
    // `on_claim` runs before the run exists, so it is runless like the base slots.
    assert_slots(
        r##"import "core"; import "core:git"; import "core:daily"
import "@test/kanban"

plan :: proc(run: core.Run, phase: string) {
  $ echo #{run.id} #{phase}
}

outer :: proc(run: core.Run) {
  plan(run, "計画")
}

claimed :: proc(card: kanban.Card, run: core.Run) {
  kanban.comment(card, "claimed in #{run.id} — 取得 ✓")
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
  on_run(run: core.Run) {
    plan(run, "run")
    outer(run)
  }
}

cards :: service(kanban) {
  BOARD
  on_claim(card: kanban.Card) {
    kanban.move_to(card, "進行中 🚧", at=.top)
    claimed(card, card)
  }
  on_run(run: core.Run, card: kanban.Card) {
    claimed(card, run)
  }
}
"##,
        r##"daemon.afkd:19:10: error: unknown name "run"
    plan(run, "start")
         ^^^
  hint: there is no run namespace: run data is a run slot's first parameter, as in on_run(run: core.Run) { … }, and a proc takes it as run: core.Run
daemon.afkd:23:13: error: unknown name "run"
      outer(run)
            ^^^
  hint: there is no run namespace: run data is a run slot's first parameter, as in on_run(run: core.Run) { … }, and a proc takes it as run: core.Run
daemon.afkd:13:3: warning: the kanban.Error? that kanban.comment returns is never used
  kanban.comment(card, "claimed in #{run.id} — 取得 ✓")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.comment(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.comment(…)
daemon.afkd:19:5: error: proc "plan" takes a core.Run, and on_start has no run
    plan(run, "start")
    ^^^^
  note: on_start, on_stop and a hook run before the run, such as on_claim, are not part of any run (lang-v2 §12.6)
  hint: call it from a run slot, such as on_run
daemon.afkd:23:7: error: proc "outer" takes a core.Run, and on_stop has no run
      outer(run)
      ^^^^^
  note: on_start, on_stop and a hook run before the run, such as on_claim, are not part of any run (lang-v2 §12.6)
  hint: call it from a run slot, such as on_run
daemon.afkd:35:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, "進行中 🚧", at=.top)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:36:5: error: proc "claimed" takes a core.Run, and on_claim has no run
    claimed(card, card)
    ^^^^^^^
  note: on_start, on_stop and a hook run before the run, such as on_claim, are not part of any run (lang-v2 §12.6)
  hint: call it from a run slot, such as on_run
"##,
    );
}

#[test]
fn on_claim_takes_no_run_in_either_spelling() {
    // A hook run before the run is passed the claimed item and nothing else (§12.6): a
    // run written into its head, under either spelling or skipped with `_`, or after the
    // item, is one error at that parameter with the whole head to write. The rest of the
    // head still lines up, and the body's reads of the run report nothing more.
    assert_slots(
        r##"import "core"
import "@test/kanban"

cards :: service(kanban) {
  BOARD
  on_claim(run: core.Run, card: kanban.Card) {
    kanban.move_to(card, "In Progress — 進行中 ✓", at=.top)
    $ echo "claimed #{card.key} in #{run.id} at #{run.scratch_dir}"
  }
  on_run(run: core.Run, card: kanban.Card) { }
}

staged :: service(kanban) {
  BOARD
  on_claim(run: afkd.Run, card: kanban.Card) {
    kanban.comment(card, "取得 ✓ #{card.title}")
  }
  on_run(run: core.Run, card: kanban.Card) { }
}

skipped :: service(kanban) {
  BOARD
  on_claim(_: core.Run, card: kanban.Card) {
    kanban.move_to(card, "Doing", at=.top)
  }
  on_run(run: core.Run, card: kanban.Card) { }
}

after :: service(kanban) {
  BOARD
  on_claim(card: kanban.Card, run: core.Run) {
    kanban.move_to(card, "Doing", at=.top)
  }
  on_run(run: core.Run, card: kanban.Card) { }
}
"##,
        r##"daemon.afkd:15:17: warning: afkd.Run is now core.Run
  on_claim(run: afkd.Run, card: kanban.Card) {
                ^^^^^^^^
  hint: write core.Run
  note: a name from a std collection needs its import in each file that uses it
daemon.afkd:6:12: error: on_claim under service(kanban) takes no run: it runs before any run exists
  on_claim(run: core.Run, card: kanban.Card) {
           ^^^^^^^^^^^^^
  hint: write on_claim(card: kanban.Card)
daemon.afkd:7:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, "In Progress — 進行中 ✓", at=.top)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:15:12: error: on_claim under service(kanban) takes no run: it runs before any run exists
  on_claim(run: afkd.Run, card: kanban.Card) {
           ^^^^^^^^^^^^^
  hint: write on_claim(card: kanban.Card)
daemon.afkd:16:5: warning: the kanban.Error? that kanban.comment returns is never used
    kanban.comment(card, "取得 ✓ #{card.title}")
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.comment(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.comment(…)
daemon.afkd:23:12: error: on_claim under service(kanban) takes no run: it runs before any run exists
  on_claim(_: core.Run, card: kanban.Card) {
           ^^^^^^^^^^^
  hint: write on_claim(card: kanban.Card)
daemon.afkd:24:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, "Doing", at=.top)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:31:31: error: on_claim under service(kanban) takes no run: it runs before any run exists
  on_claim(card: kanban.Card, run: core.Run) {
                              ^^^^^^^^^^^^^
  hint: write on_claim(card: kanban.Card)
daemon.afkd:32:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, "Doing", at=.top)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
"##,
    );
}

#[test]
fn session_per_claim_needs_a_claiming_trigger() {
    // Reached directly from a slot or through a proc; one error per setting, at the
    // first service that reaches it.
    assert_slots(
        r##"import "core"; import "core:daily"; import "core:hourly"; import "vendor:claude"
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
  on_run(run: core.Run) {
    ask()
    shared_bot <- "summarise"
    quiet <- "summarise"
  }
}

chime :: service(hourly) {
  at [ ":15" ]
  on_run(run: core.Run) {
    groomer <- "again"
  }
}

cards :: service(kanban) {
  BOARD
  on_run(run: core.Run, card: kanban.Card) {
    ask()
    odd <- "x"
  }
}
"##,
        r##"daemon.afkd:5:11: error: session per_claim needs a trigger that claims work
  session per_claim
          ^^^^^^^^^
  note: agent "groomer" is used by service "nightly" (daemon.afkd:24), and service(daily) claims nothing
  hint: drop session per_claim, or use the agent only under a claiming trigger
daemon.afkd:17:11: error: per_claim is a bare word here
  session "per_claim"
          ^^^^^^^^^^^
  hint: write per_claim, without quotes
daemon.afkd:21:3: warning: the claude.Reply that groomer <- … returns is never used
  groomer <- "groom the card"
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := groomer <- … then if !r.ok { fail(r.error) }, or drop it with _ = groomer <- …
daemon.afkd:28:5: warning: the claude.Reply that shared_bot <- … returns is never used
    shared_bot <- "summarise"
    ^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := shared_bot <- … then if !r.ok { fail(r.error) }, or drop it with _ = shared_bot <- …
daemon.afkd:29:5: warning: the claude.Reply that quiet <- … returns is never used
    quiet <- "summarise"
    ^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := quiet <- … then if !r.ok { fail(r.error) }, or drop it with _ = quiet <- …
daemon.afkd:36:5: warning: the claude.Reply that groomer <- … returns is never used
    groomer <- "again"
    ^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := groomer <- … then if !r.ok { fail(r.error) }, or drop it with _ = groomer <- …
daemon.afkd:44:5: warning: the claude.Reply that odd <- … returns is never used
    odd <- "x"
    ^^^^^^^^^^
  hint: check it, as in r := odd <- … then if !r.ok { fail(r.error) }, or drop it with _ = odd <- …
"##,
    );
    // Under claiming services only, it is clean.
    assert_slots(
        r##"import "core"; import "vendor:claude"
import "@test/kanban"

groomer :: agent(claude) {
  session per_claim
}

cards :: service(kanban) {
  BOARD
  on_run(run: core.Run, card: kanban.Card) {
    _ = groomer <- "groom #{run.id}"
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
    let src = r##"import "core"; import "core:daily"

jail :: sandbox {
  network    loopback
  read_write [ "/srv/リポ", run.scratch_dir ]
  read_only  [ run.scratch_dir, "/usr/" ]
}

nightly :: service(daily) {
  at       [ "09:00" ]
  work_dir "/srv/リポ/app"
  sandbox  jail
  on_run(run: core.Run) {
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
fn slot_parameters_are_typed_as_the_kind_declares() {
    // Each parameter reads as its kind's type, under the name the slot gives it.
    assert_slots(
        r##"import "core"; import "core:fswatch"; import "core:webhook"
import "@test/kanban"

watch :: service(fswatch) {
  paths [ "src", "docs/日本" ]
  on_run(run: core.Run, changes: list[string]) {
    for c in changes {
      $ echo #{run.id} changed #{c} in #{run.scratch_dir}
    }
  }
}

hook :: service(webhook) {
  secret "0123456789abcdef0123456789abcdef"
  on_run(run: core.Run, request: webhook.Request) {
    sig := request.headers["X-Hub ✓"] ?? ""
    if request.method == "POST" && sig != "" {
      $ deploy #{request.path} #{request.body}
    }
  }
}

cards :: service(kanban) {
  BOARD
  on_claim(item: kanban.Card) {
    kanban.move_to(item, "進行中 🚧", at=.top)
  }
  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) {
    kanban.comment(card, "landed in #{outcome.duration}: #{outcome.ok}")
    if card == card {
      $ echo #{card}
    }
    n := outcome + 1
    cost := run.cost
    why := outcome.eror
  }
  on_run(run: core.Run, card: kanban.Card) { }
}
"##,
        r##"daemon.afkd:26:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(item, "進行中 🚧", at=.top)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
daemon.afkd:29:5: warning: the kanban.Error? that kanban.comment returns is never used
    kanban.comment(card, "landed in #{outcome.duration}: #{outcome.ok}")
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.comment(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.comment(…)
daemon.afkd:31:16: error: cannot interpolate a kanban.Card
      $ echo #{card}
               ^^^^
  hint: interpolate one of its fields: #{card.<field>}
daemon.afkd:33:10: error: cannot apply + to core.Outcome and int
    n := outcome + 1
         ^^^^^^^^^^^
  hint: + takes two ints, two floats, two durations, two strings or two lists
daemon.afkd:34:17: error: core.Run has no field "cost"
    cost := run.cost
                ^^^^
  hint: its fields are id and scratch_dir
daemon.afkd:35:20: error: core.Outcome has no field "eror"
    why := outcome.eror
                   ^^^^
  hint: did you mean "error"?
"##,
    );
}
