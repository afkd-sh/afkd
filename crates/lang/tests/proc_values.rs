//! Procs as values (lang-v2 §5.1, §8.1, §8.2): a `proc(…)` type goes wherever a type goes,
//! a named proc is a value of its signature's type, and a call through such a value runs
//! the proc it holds. Each load error is a golden of the full §18.1 text a user reads.

mod support;

use afkd_lang::consts::ProcRef;
use afkd_lang::ir::{Callee, Expr, Iter, Program, Stmt, StmtKind};
use afkd_lang::Value;
use support::{assert_text, build_ir, config_dir, provider, typecheck};

/// lang-v2 §8.1's example, verbatim, with the two checks it names.
const EXAMPLE: &str = r##"Check :: struct {
  name: string,
  run:  proc(dir: string) -> bool,
}

CHECKS :: [
  Check{ name: "lint", run: lint },
  Check{ name: "test", run: run_tests },
]

retry_with :: proc(step: proc(dir: string) -> bool, dir: string, tries := 3) -> bool {
  for _ in 0..<tries {
    if step(dir) { return true }
  }
  return false
}

run_all :: proc(dir: string, on_fail: proc(name: string)? = nil) {
  for c in CHECKS {
    if !retry_with(c.run, dir) {
      if on_fail != nil { on_fail(c.name) }
      fail("#{c.name} failed")
    }
  }
}

lint :: proc(dir: string) -> bool {
  return sh("make lint").ok
}

run_tests :: proc(dir: string) -> bool {
  return sh("cargo test").ok
}
"##;

/// The example as `afkd fmt` keeps it, with a failure report, which the engine runs too.
const CHECKS: &str = include_str!("fixtures/proc_values/checks.afkd");

/// A proc type in every position a type goes, each called from `go`, and a local proc
/// passed and held in a local constant, from `locals`.
const POSITIONS: &str = include_str!("fixtures/proc_values/positions.afkd");

/// The diagnostics of a tree whose `daemon.afkd` is `src`, with `@test/kanban`
/// installed.
fn diagnostics(src: &str) -> String {
    let dir = config_dir(&[("daemon.afkd", src)]);
    let installed = [provider(dir.path(), "@test/kanban")];
    typecheck(dir.path(), &installed, &[])
}

/// The IR of a tree whose `daemon.afkd` is `src`.
#[track_caller]
fn ir_of(src: &str) -> Program {
    let dir = config_dir(&[("daemon.afkd", src)]);
    build_ir(dir.path(), &[], &[]).unwrap_or_else(|errors| panic!("did not build:\n{errors}"))
}

/// The body of proc `identity`.
#[track_caller]
fn body<'p>(program: &'p Program, identity: &str) -> &'p [Stmt] {
    let proc = program.procs.iter().find(|p| p.origin.identity == identity);
    &proc
        .unwrap_or_else(|| panic!("no proc {identity}"))
        .code
        .body
        .stmts
}

/// A proc value by identity, as the IR holds it.
fn proc_value(identity: &str) -> Value {
    Value::Proc(ProcRef::Named(identity.into()))
}

/// The callee of call `expr`.
#[track_caller]
fn callee(expr: &Expr) -> &Callee {
    match expr {
        Expr::Call { callee, .. } => callee,
        other => panic!("not a call: {other:?}"),
    }
}

#[test]
fn the_examples_proc_values_load_and_lower() {
    assert_text(&diagnostics(EXAMPLE), "");
    assert_text(&diagnostics(CHECKS), "");
    let program = ir_of(CHECKS);

    // `if step(dir) { … }`: a call through the parameter's value.
    let StmtKind::For(tries) = &body(&program, "retry_with")[0].kind else {
        panic!("a for");
    };
    let StmtKind::If(attempt) = &tries.body.stmts[0].kind else {
        panic!("an if");
    };
    assert_eq!(
        callee(&attempt.cond),
        &Callee::Value(Box::new(Expr::Local("step".into())))
    );

    // `for c in CHECKS`: the constant holds each check's proc by identity.
    let StmtKind::For(checks) = &body(&program, "run_all")[0].kind else {
        panic!("a for");
    };
    let Iter::Expr(Expr::Value(Value::List(items))) = &checks.iter else {
        panic!("CHECKS folded: {:?}", checks.iter);
    };
    let runs: Vec<&Value> = items
        .iter()
        .map(|item| match item {
            Value::Struct { fields, .. } => &fields["run"],
            other => panic!("a Check: {other:?}"),
        })
        .collect();
    assert_eq!(runs, [&proc_value("lint"), &proc_value("run_tests")]);

    // `retry_with(c.run, dir)` calls the proc, and `on_fail(c.name)` goes through the
    // optional parameter, once narrowed.
    let StmtKind::If(failed) = &checks.body.stmts[0].kind else {
        panic!("an if");
    };
    let Expr::Unary { operand, .. } = &failed.cond else {
        panic!("a negation: {:?}", failed.cond);
    };
    assert_eq!(callee(operand), &Callee::Proc("retry_with".into()));
    let StmtKind::If(told) = &failed.then.stmts[0].kind else {
        panic!("an if");
    };
    let StmtKind::Expr(call) = &told.then.stmts[0].kind else {
        panic!("a call");
    };
    assert_eq!(
        callee(call),
        &Callee::Value(Box::new(Expr::Local("on_fail".into())))
    );
}

#[test]
fn proc_types_go_wherever_a_type_goes() {
    assert_text(&diagnostics(POSITIONS), "");
    let program = ir_of(POSITIONS);
    let go = body(&program, "go");
    // `_ = pick(true)("return")`: a call through what a call returned.
    let StmtKind::Discard(call) = &go[1].kind else {
        panic!("a discard: {:?}", go[1]);
    };
    assert!(
        matches!(callee(call), Callee::Value(inner) if matches!(**inner, Expr::Call { .. })),
        "{call:?}"
    );
    // `HOOKS.lint("map item")`: the constant's literal path, folded to the proc.
    let lint = Callee::Value(Box::new(Expr::Value(proc_value("lint"))));
    assert!(
        go.iter()
            .any(|stmt| matches!(&stmt.kind, StmtKind::Discard(call) if callee(call) == &lint)),
        "{go:?}"
    );

    // A local proc is a value under its hidden identity, passed and in a local constant.
    let locals = body(&program, "locals");
    let helper = proc_value("locals::helper");
    let StmtKind::Discard(Expr::Call { args, .. }) = &locals[0].kind else {
        panic!("a discard: {:?}", locals[0]);
    };
    assert_eq!(args[0].value, Expr::Value(helper.clone()));
    let StmtKind::For(each) = &locals[1].kind else {
        panic!("a for: {:?}", locals[1]);
    };
    assert_eq!(
        each.iter,
        Iter::Expr(Expr::Value(Value::List(vec![helper])))
    );
}

#[test]
fn proc_types_fit_by_their_types_only() {
    // The parameter names a proc type writes never count; its types, their count and
    // its returns do, with no variance (§8.1).
    assert_text(
        &diagnostics(
            r##"apply :: proc(f: proc(b: int) -> bool) -> bool {
  return f(1)
}

by_a :: proc(a: int) -> bool {
  return a > 0
}

by_text :: proc(a: string) -> bool {
  return a != "名前"
}

by_two :: proc(a: int, b: int) -> bool {
  return a > b
}

by_count :: proc(a: int) -> int {
  return a
}

maybe :: proc(a: int?) -> bool {
  return a != nil
}

go :: proc() {
  _ = apply(by_a)
  _ = apply(by_text)
  _ = apply(by_two)
  _ = apply(by_count)
  _ = apply(maybe)
}
"##,
        ),
        r#"daemon.afkd:27:13: error: expected proc(b: int) -> bool, found proc(a: string) -> bool
  _ = apply(by_text)
            ^^^^^^^
  note: parameter f of apply is declared here (daemon.afkd:1)
daemon.afkd:28:13: error: expected proc(b: int) -> bool, found proc(a: int, b: int) -> bool
  _ = apply(by_two)
            ^^^^^^
  note: parameter f of apply is declared here (daemon.afkd:1)
daemon.afkd:29:13: error: expected proc(b: int) -> bool, found proc(a: int) -> int
  _ = apply(by_count)
            ^^^^^^^^
  note: parameter f of apply is declared here (daemon.afkd:1)
daemon.afkd:30:13: error: expected proc(b: int) -> bool, found proc(a: int?) -> bool
  _ = apply(maybe)
            ^^^^^
  note: parameter f of apply is declared here (daemon.afkd:1)
"#,
    );
}

#[test]
fn positional_defaults_are_part_of_the_type() {
    // A proc with positional defaults is a value of its full signature (§8.1).
    assert_text(
        &diagnostics(
            r##"retry :: proc(cmd: string, tries := 3) -> bool {
  return tries > 0 && cmd != ""
}

with_tries :: proc(step: proc(c: string, t: int) -> bool) -> bool {
  return step("make — テスト", 2)
}

without :: proc(step: proc(c: string) -> bool) -> bool {
  return step("make")
}

go :: proc() {
  _ = with_tries(retry)
  _ = without(retry)
}
"##,
        ),
        r#"daemon.afkd:15:15: error: expected proc(c: string) -> bool, found proc(cmd: string, tries: int) -> bool
  _ = without(retry)
              ^^^^^
  note: parameter step of without is declared here (daemon.afkd:9)
"#,
    );
}

#[test]
fn what_is_not_a_proc_value() {
    // A proc with a `~` parameter, a prelude function and a plugin action are no values;
    // proc values neither compare nor interpolate, and a struct holding one does not
    // compare either. An optional proc compares with nil only.
    assert_text(
        &diagnostics(
            r##"import "@test/kanban"

Check :: struct {
  name: string,
  run:  proc(dir: string) -> bool,
}

notify :: proc(text: string, ~via := "slack") {
  $ echo #{text} #{via}
}

lint :: proc(dir: string) -> bool {
  return dir != ""
}

go :: proc(f: proc(dir: string) -> bool, g: proc(dir: string) -> bool, on_fail: proc()?) {
  a := notify
  b := sh
  c := kanban.comment
  same := f == g
  found := contains([ g, lint ], f)
  $ echo #{f} — ✓
  set := on_fail == nil
  one := Check{ name: "lint", run: lint }
  equal := one == one
}
"##,
        ),
        r#"daemon.afkd:17:8: error: proc "notify" is not a value: its parameter ~via is named-only
  a := notify
       ^^^^^^
  hint: a proc value takes its arguments in order: drop the ~ from via, or call it: notify(…)
daemon.afkd:18:8: error: prelude function "sh" is not a value
  b := sh
       ^^
  hint: call it: sh(…)
daemon.afkd:19:8: error: kanban.comment is an action of plugin kanban, not a value
  c := kanban.comment
       ^^^^^^^^^^^^^^
  hint: call it: kanban.comment(…)
daemon.afkd:20:11: error: proc(dir: string) -> bool values cannot be compared
  same := f == g
          ^^^^^^
  hint: a proc value is code, not data, so it never compares; a proc(…)? compares only with nil
daemon.afkd:21:12: error: proc(dir: string) -> bool values cannot be compared
  found := contains([ g, lint ], f)
           ^^^^^^^^^^^^^^^^^^^^^^^^
  hint: a proc value is code, not data, so it never compares; a proc(…)? compares only with nil
daemon.afkd:22:12: error: cannot interpolate a proc(dir: string) -> bool
  $ echo #{f} — ✓
           ^
  hint: a proc value is code, not text: interpolate a name kept beside it
daemon.afkd:25:12: error: Check values cannot be compared
  equal := one == one
           ^^^^^^^^^^
  hint: compare their fields one by one
"#,
    );
}

#[test]
fn named_arguments_through_a_value() {
    // A proc type's names do not count, so a call through one passes each in order.
    assert_text(
        &diagnostics(
            r##"retry :: proc(step: proc(dir: string, tries: int) -> bool) -> bool {
  return step(tries=3, dir="/srv/リポ")
}
"##,
        ),
        r#"daemon.afkd:2:15: error: a call through a proc value takes no named arguments
  return step(tries=3, dir="/srv/リポ")
              ^^^^^
  hint: drop "tries=" and pass it in its place
daemon.afkd:2:24: error: a call through a proc value takes no named arguments
  return step(tries=3, dir="/srv/リポ")
                       ^^^
  hint: drop "dir=" and pass it in its place
"#,
    );
}

#[test]
fn optional_procs_narrow_before_a_call() {
    assert_text(
        &diagnostics(
            r##"run_all :: proc(on_fail: proc(name: string)? = nil, on_done: (proc() -> bool)? = nil) {
  on_fail("lint")
  ok := on_done()
}
"##,
        ),
        r#"daemon.afkd:2:3: error: cannot call on_fail, a proc(name: string)?, which may be nil
  on_fail("lint")
  ^^^^^^^
  hint: on_fail may be nil: check it first with if on_fail != nil { … }, or give a fallback: on_fail ?? …
daemon.afkd:3:9: error: cannot call on_done, a (proc() -> bool)?, which may be nil
  ok := on_done()
        ^^^^^^^
  hint: on_done may be nil: check it first with if on_done != nil { … }, or give a fallback: on_done ?? …
"#,
    );
    assert_text(
        &diagnostics(
            r##"run_all :: proc(on_fail: proc(name: string)? = nil, on_done: (proc() -> bool)? = nil) {
  if on_fail != nil {
    on_fail("lint — 失敗")
  }
  if on_done == nil {
    return
  }
  if !on_done() {
    fail("done refused")
  }
}
"##,
        ),
        "",
    );
}

#[test]
fn nil_hints_write_an_optional_proc_in_parentheses() {
    // `?` binds to the nearest type (§5.1), so a hint making a proc type that returns
    // something optional writes it in parentheses: `proc() -> bool?` returns a `bool?`.
    assert_text(
        &diagnostics(
            r##"run_all :: proc(on_fail: proc(name: string) -> bool = nil, on_done: proc(name: string) -> bool? = nil) {
  x: proc(dir: string) -> bool = nil
}

mk :: proc() -> proc(dir: string) -> bool {
  return nil
}
"##,
        ),
        r#"daemon.afkd:1:55: error: expected proc(name: string) -> bool, found nil
run_all :: proc(on_fail: proc(name: string) -> bool = nil, on_done: proc(name: string) -> bool? = nil) {
                                                      ^^^
  note: parameter on_fail is declared here (daemon.afkd:1)
  hint: make parameter on_fail a (proc(name: string) -> bool)? to hold nil
daemon.afkd:1:99: error: expected proc(name: string) -> bool?, found nil
run_all :: proc(on_fail: proc(name: string) -> bool = nil, on_done: proc(name: string) -> bool? = nil) {
                                                                                                  ^^^
  note: parameter on_done is declared here (daemon.afkd:1)
  hint: make parameter on_done a (proc(name: string) -> bool?)? to hold nil
daemon.afkd:2:34: error: expected proc(dir: string) -> bool, found nil
  x: proc(dir: string) -> bool = nil
                                 ^^^
  note: local x is declared here (daemon.afkd:2)
  hint: make local x a (proc(dir: string) -> bool)? to hold nil
daemon.afkd:6:10: error: expected proc(dir: string) -> bool, found nil
  return nil
         ^^^
  note: mk returns proc(dir: string) -> bool (daemon.afkd:5)
  hint: declare the return type (proc(dir: string) -> bool)? to return nil
"#,
    );
}

#[test]
fn calls_through_values_return_as_their_type_says() {
    // A value whose type returns nothing is a statement only, and one that returns
    // several values is destructured (§6.6, §8.2).
    assert_text(
        &diagnostics(
            r##"go :: proc(log: proc(line: string), pair: proc() -> (string, int)) {
  x := log("one")
  y := pair()
  name, n := pair()
  log("#{name} #{n}")
  pair()
}
"##,
        ),
        r#"daemon.afkd:2:8: error: log returns nothing, so it is a statement only
  x := log("one")
       ^^^^^^^^^^
  hint: call it on a line of its own
daemon.afkd:3:8: error: pair returns 2 values, where one value is expected
  y := pair()
       ^^^^^^
  hint: destructure them first, one name per value: a, b := pair(…)
daemon.afkd:6:3: warning: the 2 values that pair returns are never used
  pair()
  ^^^^^^
  hint: use them: a, b := pair(…), or drop them with _ = pair(…)
"#,
    );
}

#[test]
fn a_cycle_through_a_proc_value_is_recursion() {
    // A call through a value of a proc type reaches every proc of the type used as a
    // value anywhere (§8.2): here `a` itself.
    assert_text(
        &diagnostics(
            r##"HOOKS :: [ a ]

a :: proc() {
  for h in HOOKS {
    h()
  }
}
"##,
        ),
        r#"daemon.afkd:5:5: error: recursive call: a -> a
    h()
    ^^^
  hint: a proc cannot call itself, directly or through other procs
"#,
    );
    // `b` calls nothing, so `a` reaches no cycle.
    assert_text(
        &diagnostics(
            r##"HOOKS :: [ b ]

a :: proc() {
  for h in HOOKS {
    h()
  }
}

b :: proc() {
  $ echo b — ✓
}
"##,
        ),
        "",
    );
    // A call in one package reaches a proc another package uses as a value.
    let dir = config_dir(&[
        (
            "daemon.afkd",
            "import \"shared\"\n\nMINE :: [ start ]\n\nstart :: proc() {\n  shared.tick()\n}\n",
        ),
        (
            "shared/shared.afkd",
            "\nHOOKS :: [ step ]\n\nstep :: proc() {\n}\n\ntick :: proc() {\n  for h in HOOKS {\n    h()\n  }\n}\n",
        ),
    ]);
    assert_text(
        &typecheck(dir.path(), &[], &[]),
        r#"daemon.afkd:6:3: error: recursive call: start -> shared.tick -> start
  shared.tick()
  ^^^^^^^^^^^^^
  hint: a proc cannot call itself, directly or through other procs
"#,
    );
}

#[test]
fn calls_through_values_reach_agents() {
    // An agent a proc sends to is used by every service that reaches the proc, through a
    // call by name or through a value of its type (§9.4).
    assert_text(
        &diagnostics(
            r##"import "core"; import "core:schedule"; import "vendor:claude"

groomer :: agent(claude) {
  session per_claim
}

groom :: proc() {
  groomer <- "groom the board — 日本"
}

HOOKS :: [ groom ]

nightly :: service(daily) {
  at [ "09:00" ]
  on_run(run: core.Run) {
    for h in HOOKS {
      h()
    }
  }
}
"##,
        ),
        r#"daemon.afkd:4:11: error: session per_claim needs a trigger that claims work
  session per_claim
          ^^^^^^^^^
  note: agent "groomer" is used by service "nightly" (daemon.afkd:13), and service(daily) claims nothing
  hint: drop session per_claim, or use the agent only under a claiming trigger
daemon.afkd:8:3: warning: the claude.Reply that groomer <- … returns is never used
  groomer <- "groom the board — 日本"
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := groomer <- … then if !r.ok { fail(r.error) }, or drop it with _ = groomer <- …
"#,
    );
}

#[test]
fn schema_value_fields_hold_procs() {
    // A value field may hold procs inside a list (§5.11); a field whose whole type is a
    // proc type stays a slot, never optional, and read as a value it is still an error.
    let schema = r##"import "core"; import "core:schedule"

Target :: schema {
  host:    string,
  checks:  list[proc() -> bool],
  on_done: proc(),
}

lint :: proc() -> bool {
  $ echo lint
  return true
}

run_tests :: proc() -> bool {
  return sh("cargo test").ok
}

staging :: Target {
  host   "staging.example.com"
  checks lint, run_tests
}

production :: Target {
  host   "例え.example.com"
  checks lint
}

deploy :: proc(t: Target) {
  for check in t.checks {
    if !check() {
      fail("#{t.host} failed a check")
    }
  }
  t.on_done()
}
"##;
    assert_text(&diagnostics(schema), "");
    assert_text(
        &diagnostics(&format!(
            "{schema}\nHooks :: schema {{\n  on_done: (proc() -> bool)?,\n}}\n\nread :: proc() {{\n  f := staging.on_done\n}}\n"
        )),
        r#"daemon.afkd:38:28: error: a slot field is never optional
  on_done: (proc() -> bool)?,
                           ^
  hint: a slot that returns nothing may be left out of an instance already
daemon.afkd:42:16: error: "on_done" is a slot of Target, called rather than read
  f := staging.on_done
               ^^^^^^^
  hint: call it: staging.on_done(…)
"#,
    );
}
