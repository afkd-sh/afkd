//! Procs as values (lang-v2 §5.1, §8.1, §8.2) as the IR lowers them: a call through a
//! value of a `proc(…)` type, and a named or local proc held as a value. Whether a
//! program's proc values check (where a proc type goes, what fits it, what is no value)
//! is the conformance cases in `tests/conformance/procs/`.

use afkd_lang::consts::ProcRef;
use afkd_lang::ir::{Callee, Expr, Iter, Program, Stmt, StmtKind};
use afkd_lang::Value;
use support::{assert_text, build_ir, config_dir, provider, typecheck};

mod support;

/// lang-v2 §8.1's example (the case `procs/the_spec_proc_values_example.afkd`) as
/// `afkd fmt` keeps it, with a failure report, which the engine runs too.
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
fn the_checks_example_loads_and_lowers() {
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
    // `HOOKS["lint"]("map item")`: the constant's literal path, folded to the proc.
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
