//! Local `::` definitions (reference §5.4): constants, structs, enums, agents, jails
//! and procs declared inside a proc's or slot's block, scoped to it, checked at load as
//! a top-level one is, and hoisted by the IR builder under `<owner>::<name>`. What each
//! loads and reports are cases in `conformance/procs/`; these tests pin the hoisting.

use afkd_lang::ast::DefKind;
use afkd_lang::ir::{Arg, Callee, DefRef, Expr, Iter, Program, SettingValue, StmtKind};
use afkd_lang::Value;

use crate::support::{build_ir, case_source, config_dir};

/// The reference §5.4 example, with a service that calls it: the case that checks it clean.
const EXAMPLE: &str = include_str!("conformance/procs/local_definitions_card_example.afk");

/// The IR of a tree whose `daemon.afk` is `src`.
#[track_caller]
fn ir_of(src: &str) -> Program {
    let dir = config_dir(&[("daemon.afk", src)]);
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
            | StmtKind::Discard(Expr::Send { agent, .. })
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

#[test]
fn the_local_definitions_example_hoists() {
    let program = ir_of(case_source(EXAMPLE));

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
        Some(&SettingValue::Word("High".into()))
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
        value: Expr::Binary { lhs, .. },
        ..
    } = &repeat.body.stmts[0].kind
    else {
        panic!("a fallback: {:?}", repeat.body.stmts[0]);
    };
    let Expr::Call { callee, args } = &**lhs else {
        panic!("an ok: {:?}", repeat.body.stmts[0]);
    };
    assert_eq!(
        *callee,
        Callee::Std {
            ns: None,
            name: "ok"
        }
    );
    let [Arg {
        value: Expr::Send { agent: to, .. },
        ..
    }] = args.as_slice()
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
fn a_local_definition_is_visible_in_its_whole_block_and_nested_blocks() {
    let program = ir_of(
        r#"import "ai:claude"

review :: proc(diff: str) {
  _early := ask critic("before the declaration")
  critic :: agent(claude) { model "opus" }
  if diff != "" {
    _ = ask critic("nested if: #{diff}")
    for _ in 0..<2 {
      _ = ask critic("nested for")
    }
    parallel {
      _ = ask critic("branch")
    }
  }
  helper :: proc() {
    _ = ask critic("from a local proc")
    inner :: agent(claude) { model "haiku" }
    _ = ask inner("deep")
  }
  helper()
  {
    twin :: agent(claude) { model "a" }
    _ = ask twin("one")
  }
  {
    twin :: agent(claude) { model "b" }
    _ = ask twin("two")
  }
}
"#,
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
