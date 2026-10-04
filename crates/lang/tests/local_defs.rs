//! Local `::` definitions (lang-v2 §4.5): constants, structs, enums, agents, sandboxes
//! and procs declared inside a proc's or slot's block, scoped to it, checked at load as
//! a top-level one is, and hoisted by the IR builder under `<owner>::<name>`.

mod support;

use afkd_lang::ast::DefKind;
use afkd_lang::ir::{Callee, DefRef, Expr, Iter, Program, SettingValue, Settings, StmtKind};
use afkd_lang::Value;
use support::{assert_typecheck, build_ir, config_dir, provider};

/// The main file of a tree whose package `apps` holds the files under test.
const MAIN: (&str, &str) = ("daemon.afkd", "\nimport \"apps\"\n");

const EXAMPLE: &str = r##"import "core"
import "core:schedule"
import "vendor:claude"

review :: proc(run: core.Run, diff: string) -> bool {
  critic :: agent(claude) {
    model  "opus"
    effort high
  }
  MAX_TRIES :: 3

  for _ in 0..<MAX_TRIES {
    r := critic <- "is this diff safe to ship? #{diff}"
    if r.ok && r.text == "yes" { return true }
  }
  return false
}

site :: service(interval) {
  every 30m
  on_run(run: core.Run) {
    ok := review(run, "rename ünï — 日本")
    $ echo #{ok}
  }
}
"##;

/// The IR of a tree whose `daemon.afkd` is `src`.
#[track_caller]
fn ir_of(src: &str) -> Program {
    let dir = config_dir(&[("daemon.afkd", src)]);
    match build_ir(dir.path(), &[], &[]) {
        Ok(program) => program,
        Err(errors) => panic!("expected a clean build, got:\n{errors}"),
    }
}

/// An agent reference by identity.
fn agent(identity: &str) -> Expr {
    Expr::Def(DefRef {
        kind: DefKind::Agent,
        identity: identity.into(),
    })
}

/// The agent each statement of `stmts` sends to, in order, nested blocks included.
fn sends(stmts: &[afkd_lang::ir::Stmt]) -> Vec<String> {
    let mut out = Vec::new();
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::Expr(Expr::Send { agent, .. })
            | StmtKind::Let {
                value: Expr::Send { agent, .. },
                ..
            } => {
                if let Expr::Def(def) = &**agent {
                    out.push(def.identity.clone());
                }
            }
            StmtKind::If(stmt) => out.extend(sends(&stmt.then.stmts)),
            StmtKind::For(stmt) => out.extend(sends(&stmt.body.stmts)),
            StmtKind::Parallel {
                body: afkd_lang::ir::ParallelBody::Block(block),
                ..
            }
            | StmtKind::Block(block) => out.extend(sends(&block.stmts)),
            _ => {}
        }
    }
    out
}

/// The statements of code slot `key` of `settings`.
#[track_caller]
fn slot<'s>(settings: &'s Settings, key: &str) -> &'s [afkd_lang::ir::Stmt] {
    match settings.get(key) {
        Some(SettingValue::Code(code)) => &code.body.stmts,
        other => panic!("{key} is not a code slot: {other:?}"),
    }
}

#[test]
fn the_cards_example_checks_clean_and_hoists() {
    let dir = config_dir(&[("daemon.afkd", EXAMPLE)]);
    assert_typecheck(dir.path(), &[], &[], "");
    let program = ir_of(EXAMPLE);

    let [critic] = program.agents.as_slice() else {
        panic!("one agent: {:?}", program.agents);
    };
    assert_eq!(critic.origin.identity, "review::critic");
    assert_eq!(critic.origin.package, "main");
    assert_eq!(critic.origin.line, 6);
    assert_eq!(
        critic.settings.get("model"),
        Some(&SettingValue::Value(Value::Str("opus".into())))
    );
    assert_eq!(
        critic.settings.get("effort"),
        Some(&SettingValue::Word("high".into()))
    );

    let [review] = program.procs.as_slice() else {
        panic!("one proc: {:?}", program.procs);
    };
    assert_eq!(review.origin.identity, "review");
    // The declarations build no statement: the `for` and the `return` remain.
    let stmts = &review.code.body.stmts;
    assert_eq!(stmts.len(), 2, "{stmts:#?}");
    let StmtKind::For(repeat) = &stmts[0].kind else {
        panic!("a for: {:?}", stmts[0]);
    };
    assert_eq!(
        repeat.iter,
        Iter::Range {
            lo: Expr::Value(Value::Int(0)),
            hi: Expr::Value(Value::Int(3)),
        }
    );
    let StmtKind::Let {
        value: Expr::Send { agent: to, .. },
        ..
    } = &repeat.body.stmts[0].kind
    else {
        panic!("a send: {:?}", repeat.body.stmts[0]);
    };
    assert_eq!(**to, agent("review::critic"));

    // Hidden from the daemon's own lists: the one service is `site`.
    let services: Vec<&str> = program
        .services
        .iter()
        .map(|s| s.origin.identity.as_str())
        .collect();
    assert_eq!(services, ["site"]);
}

#[test]
fn local_names_are_unknown_outside_their_block() {
    let dir = config_dir(&[
        ("daemon.afkd", "\nimport \"apps\"\nimport \"shared\"\n"),
        (
            "apps/review.afkd",
            r##"import "core"; import "core:schedule"; import "vendor:claude"

review :: proc(diff: string) -> bool {
  critic :: agent(claude) { model "opus" }
  MAX_TRIES :: 3
  for _ in 0..<MAX_TRIES {
    r := critic <- "is this safe? #{diff}"
    if r.ok { return true }
  }
  return false
}

other :: proc() {
  r := critic <- "hi — 日本"
  n := MAX_TRIES
}

site :: service(interval) {
  every 30m
  on_run(run: core.Run) {
    critic <- "from a slot"
  }
}
"##,
        ),
        (
            "apps/more.afkd",
            r##"
again :: proc() -> int { return MAX_TRIES + 1 }
"##,
        ),
        (
            "shared/reader.afkd",
            r##"import "apps"

read :: proc() -> int { return apps.MAX_TRIES }
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"apps/more.afkd:2:33: error: unknown name "MAX_TRIES"
again :: proc() -> int { return MAX_TRIES + 1 }
                                ^^^^^^^^^
apps/review.afkd:14:8: error: unknown name "critic"
  r := critic <- "hi — 日本"
       ^^^^^^
apps/review.afkd:15:8: error: unknown name "MAX_TRIES"
  n := MAX_TRIES
       ^^^^^^^^^
apps/review.afkd:21:5: error: unknown name "critic"
    critic <- "from a slot"
    ^^^^^^
shared/reader.afkd:3:37: error: package apps has no name "MAX_TRIES"
read :: proc() -> int { return apps.MAX_TRIES }
                                    ^^^^^^^^^
"##,
    );
}

#[test]
fn a_local_definition_is_visible_in_its_whole_block_and_nested_blocks() {
    let program = ir_of(
        r##"import "vendor:claude"

review :: proc(diff: string) {
  early := critic <- "before the declaration"
  critic :: agent(claude) { model "opus" }
  if diff != "" {
    critic <- "nested if: #{diff}"
    for _ in 0..<2 {
      critic <- "nested for"
    }
    parallel {
      critic <- "branch"
    }
  }
  helper :: proc() {
    critic <- "from a local proc"
    inner :: agent(claude) { model "haiku" }
    inner <- "deep"
  }
  helper()
  {
    twin :: agent(claude) { model "a" }
    twin <- "one"
  }
  {
    twin :: agent(claude) { model "b" }
    twin <- "two"
  }
}
"##,
    );
    let agents: Vec<(&str, &SettingValue)> = program
        .agents
        .iter()
        .map(|a| (a.origin.identity.as_str(), a.settings.get("model").unwrap()))
        .collect();
    let model = |m: &str| SettingValue::Value(Value::Str(m.into()));
    assert_eq!(
        agents,
        [
            ("review::critic", &model("opus")),
            ("review::helper::inner", &model("haiku")),
            ("review::twin", &model("a")),
            ("review::twin#2", &model("b")),
        ]
    );
    let procs: Vec<&str> = program
        .procs
        .iter()
        .map(|p| p.origin.identity.as_str())
        .collect();
    assert_eq!(procs, ["review::helper", "review"]);
    let review = &program.procs[1].code.body.stmts;
    assert_eq!(
        sends(review),
        [
            "review::critic",
            "review::critic",
            "review::critic",
            "review::critic",
            "review::twin",
            "review::twin#2",
        ]
    );
    let StmtKind::Expr(Expr::Call { callee, .. }) = &review[2].kind else {
        panic!("the call to helper: {:?}", review[2]);
    };
    assert_eq!(*callee, Callee::Proc("review::helper".into()));
    assert_eq!(
        sends(&program.procs[0].code.body.stmts),
        ["review::critic", "review::helper::inner"]
    );
}

#[test]
fn services_queues_and_daemon_stay_top_level() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/kinds.afkd",
            r##"import "core"; import "core:schedule"

deploy :: proc() {
  lane :: queue
  nightly :: service(interval) { every 1h }
  daemon { listen "127.0.0.1:7070" }
  for k in [ "blog", "日本" ] {
    HOOKS[k] :: 1
  }
  $ echo after
}

site :: service(interval) {
  every 30m
  on_run(run: core.Run) {
    jobs :: queue { slots 2 }
    watcher :: service(interval) {
      every 5m
    }
    daemon {
      runs_dir "/srv/runs"
    }
    $ echo run
  }
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"apps/kinds.afkd:6:3: error: the daemon block is declared at the top level, not inside a proc or slot
  daemon { listen "127.0.0.1:7070" }
  ^^^^^^
  hint: move it to the top level of a file of package main: the daemon finds its block only there
apps/kinds.afkd:20:5: error: the daemon block is declared at the top level, not inside a proc or slot
    daemon {
    ^^^^^^
  hint: move it to the top level of a file of package main: the daemon finds its block only there
apps/kinds.afkd:4:3: error: a queue is declared at the top level, not inside a proc or slot
  lane :: queue
  ^^^^
  hint: move "lane" to the top level of the file: the daemon finds services, queues and the daemon block only there
apps/kinds.afkd:5:3: error: a service is declared at the top level, not inside a proc or slot
  nightly :: service(interval) { every 1h }
  ^^^^^^^
  hint: move "nightly" to the top level of the file: the daemon finds services, queues and the daemon block only there
apps/kinds.afkd:8:5: error: an indexed name is declared only in a top-level template for
    HOOKS[k] :: 1
    ^^^^^^^^
  hint: move the for and its declarations to the top level of the file
apps/kinds.afkd:16:5: error: a queue is declared at the top level, not inside a proc or slot
    jobs :: queue { slots 2 }
    ^^^^
  hint: move "jobs" to the top level of the file: the daemon finds services, queues and the daemon block only there
apps/kinds.afkd:17:5: error: a service is declared at the top level, not inside a proc or slot
    watcher :: service(interval) {
    ^^^^^^^
  hint: move "watcher" to the top level of the file: the daemon finds services, queues and the daemon block only there
"##,
    );
}

#[test]
fn a_local_definition_reads_no_local() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/reads.afkd",
            r##"import "core"; import "core:env"; import "vendor:claude"

ship :: proc(model: string, paths: list[string]) {
  tag := "v1 — ünï"
  writer :: agent(claude) {
    model model
  }
  LABEL :: "release #{tag}"
  for p in paths {
    jail :: sandbox {
      read_only p
    }
  }
  helper :: proc() -> string {
    return model
  }
  REGION_NAME :: env.REGION
  writer <- "ship #{LABEL} to #{REGION_NAME}: #{helper()}"
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[("REGION", "eu-west-1")],
        r##"apps/reads.afkd:6:11: error: parameter "model" cannot be read in a local definition
    model model
          ^^^^^
  note: "writer" is evaluated at load, before any run, as a top-level definition is
  hint: use a literal, a constant or env.NAME
apps/reads.afkd:8:23: error: local "tag" cannot be read in a local definition
  LABEL :: "release #{tag}"
                      ^^^
  note: "LABEL" is evaluated at load, before any run, as a top-level definition is
  hint: use a literal, a constant or env.NAME
apps/reads.afkd:11:17: error: loop variable "p" cannot be read in a local definition
      read_only p
                ^
  note: "jail" is evaluated at load, before any run, as a top-level definition is
  hint: use a literal, a constant or env.NAME
apps/reads.afkd:15:12: error: local proc "helper" cannot capture parameter "model"
    return model
           ^^^^^
  hint: add a parameter to "helper" and pass model in
"##,
    );
}

#[test]
fn a_local_definition_shadows_nothing() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/shadow.afkd",
            r##"import "core"; import "core:fs"; import "vendor:claude"

GLOBAL :: 1

shadowy :: proc(diff: string) {
  early := 1
  diff :: agent(claude) { model "opus" }
  early :: proc() {
  }
  GLOBAL :: 3
  fs :: proc() {
  }
  OUTER :: 5
  {
    OUTER :: 6
  }
  late :: agent(claude) { model "opus" }
  late := 7
  TWICE :: 1
  TWICE :: 2
  Mixed :: struct { a: int }
  MIXED :: 3
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"apps/shadow.afkd:6:3: error: "early" is already declared
  early := 1
  ^^^^^
  note: the local definition early is here (apps/shadow.afkd:8)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
apps/shadow.afkd:7:3: error: "diff" is already declared
  diff :: agent(claude) { model "opus" }
  ^^^^
  note: the parameter diff is here (apps/shadow.afkd:5)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
apps/shadow.afkd:10:3: error: "GLOBAL" is already declared
  GLOBAL :: 3
  ^^^^^^
  note: the top-level GLOBAL is here (apps/shadow.afkd:3)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
apps/shadow.afkd:11:3: error: "fs" is already declared
  fs :: proc() {
  ^^
  note: the imported std package fs is here (apps/shadow.afkd:1)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
apps/shadow.afkd:15:5: error: "OUTER" is already declared
    OUTER :: 6
    ^^^^^
  note: the local definition OUTER is here (apps/shadow.afkd:13)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
apps/shadow.afkd:18:3: error: "late" is already declared
  late := 7
  ^^^^
  note: the local definition late is here (apps/shadow.afkd:17)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
apps/shadow.afkd:20:3: error: "TWICE" is declared twice in this block
  TWICE :: 2
  ^^^^^
  note: the first is here (apps/shadow.afkd:19)
  hint: rename one of them, or delete one
apps/shadow.afkd:22:3: error: "MIXED" and "Mixed" differ only in case
  MIXED :: 3
  ^^^^^
  note: "Mixed" is declared here (apps/shadow.afkd:21)
  hint: names are case-sensitive but must not differ only in case; rename one
"##,
    );
}

#[test]
fn local_definitions_check_like_top_level_ones() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/likes.afkd",
            r##"import "core"; import "core:schedule"; import "vendor:claude"

likes :: proc() {
  max_tries :: 3
  Critic :: agent(claude) { modle "opus" }
  A :: B
  B :: A
  CALLED :: len("x")
  helper :: proc() {
    s := self
    helper()
  }
  Repo :: struct { path: string, tries: int }
  Stage :: enum { draft, live }
  R :: Repo{ path: "/srv/日本", tries: 2 }
  p: string = R.path
  st: Stage = .live
  q: Stage = Stage.live
  wrong: int = R.path
  ZERO :: 0
  parallel(max=ZERO) {
    $ echo a
  }
}

nightly :: service(daily) {
  at [ "09:00" ]
  on_run(run: core.Run) {
    groomer :: agent(claude) {
      session per_claim
    }
    groomer <- "groom"
  }
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"apps/likes.afkd:4:3: error: constant "max_tries" is not UPPER_SNAKE
  max_tries :: 3
  ^^^^^^^^^
  hint: rename it to "MAX_TRIES"
apps/likes.afkd:5:3: error: agent "Critic" is not lower_snake
  Critic :: agent(claude) { modle "opus" }
  ^^^^^^
  hint: rename it to "critic"
apps/likes.afkd:6:3: error: constant cycle: A -> B -> A
  A :: B
  ^
  hint: a constant cannot depend on itself
apps/likes.afkd:8:13: error: a constant must be known at load: a call is not
  CALLED :: len("x")
            ^^^^^^^^
  hint: a constant holds literals, other constants, env.*, operators, interpolation, lists, maps and struct literals
apps/likes.afkd:10:10: error: self is valid only in a service's own slots
    s := self
         ^^^^
  hint: a proc takes the service as a parameter, such as s: core.Service, and the slot passes self
apps/likes.afkd:5:29: error: unknown setting "modle" for agent(claude)
  Critic :: agent(claude) { modle "opus" }
                            ^^^^^
  hint: did you mean "model"?
apps/likes.afkd:11:5: error: recursive call: helper -> helper
    helper()
    ^^^^^^^^
  hint: a proc cannot call itself, directly or through other procs
apps/likes.afkd:19:16: error: expected int, found string
  wrong: int = R.path
               ^^^^^^
  note: local wrong is declared here (apps/likes.afkd:19)
apps/likes.afkd:21:16: error: max must be at least 1, not 0
  parallel(max=ZERO) {
               ^^^^
  hint: give max 1 or more, or drop it to start every branch at once
apps/likes.afkd:30:15: error: session per_claim needs a trigger that claims work
      session per_claim
              ^^^^^^^^^
  note: agent "groomer" is used by service "nightly" (apps/likes.afkd:26), and service(daily) claims nothing
  hint: drop session per_claim, or use the agent only under a claiming trigger
"##,
    );
}

#[test]
fn each_local_struct_reads_its_own_fields() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/types.afkd",
            r##"
first :: proc() -> int {
  Pair :: struct { a: int }
  P :: Pair{ a: 1 }
  return P.a
}

second :: proc() {
  Pair :: struct { b: string }
  x: Pair = Pair{ a: 1 }
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"apps/types.afkd:10:13: error: Pair is missing field "b"
  x: Pair = Pair{ a: 1 }
            ^^^^
  hint: add b: … to the literal; struct fields have no defaults
apps/types.afkd:10:19: error: Pair has no field "a"
  x: Pair = Pair{ a: 1 }
                  ^
  hint: its fields are b
"##,
    );
}

#[test]
fn templated_owners_expand_their_local_definitions() {
    let program = ir_of(
        r##"import "core"; import "core:schedule"; import "vendor:claude"

SITES :: { blog: "Blog — 日本", shop: "Shop" }

for name, title in SITES {
  hooks[name] :: service(interval) {
    every 1h
    on_run(run: core.Run) {
      URL :: "https://#{name}.example"
      scout :: agent(claude) {
        model "sonnet"
        allow "WebFetch(domain:#{name}.example)"
      }
      scout <- "check #{URL} for #{title}"
    }
  }
}
"##,
    );
    let agents: Vec<(&str, &SettingValue)> = program
        .agents
        .iter()
        .map(|a| (a.origin.identity.as_str(), a.settings.get("allow").unwrap()))
        .collect();
    let allow = |site: &str| {
        SettingValue::Value(Value::List(vec![Value::Str(format!(
            "WebFetch(domain:{site}.example)"
        ))]))
    };
    assert_eq!(
        agents,
        [
            ("hooks.blog::scout", &allow("blog")),
            ("hooks.shop::scout", &allow("shop")),
        ]
    );
    for (service, site, title) in [
        (&program.services[0], "blog", "Blog — 日本"),
        (&program.services[1], "shop", "Shop"),
    ] {
        let [send] = slot(&service.settings, "on_run") else {
            panic!("one statement");
        };
        let StmtKind::Expr(Expr::Send { agent: to, prompt }) = &send.kind else {
            panic!("a send: {send:?}");
        };
        assert_eq!(**to, agent(&format!("hooks.{site}::scout")));
        let Expr::Str(parts) = &**prompt else {
            panic!("an interpolated prompt: {prompt:?}");
        };
        let folded: Vec<String> = parts
            .iter()
            .map(|part| match part {
                afkd_lang::ir::Part::Text(text) => text.clone(),
                afkd_lang::ir::Part::Interp(Expr::Value(Value::Str(text))) => text.clone(),
                other => panic!("folded at load: {other:?}"),
            })
            .collect();
        assert_eq!(
            folded.concat(),
            format!("check https://{site}.example for {title}")
        );
    }
}

#[test]
fn a_local_agent_under_a_claiming_service_is_clean() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core"; import "vendor:claude"
import "@test/kanban"

cards :: service(kanban) {
  board "https://kanban.example/b/1"; api_key "k"; token "t"; pick_from "Up for Grabs"
  on_run(run: core.Run, card: kanban.Card) {
    groomer :: agent(claude) {
      session per_claim
    }
    groomer <- "groom #{run.id}"
  }
}
"##,
    )]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(dir.path(), &installed, &[], "");
}
