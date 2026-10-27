//! A conversation is a value (lang-v2 §9.5): `claude.session_open(agent)` opens a new
//! one and `claude.session_open(agent, key)` resumes the one stored under `key`, each a
//! `claude.Session` that `<-` sends to as it sends to an agent, with the agent's reply
//! type. A session is a handle: it is passed, returned and stored, compares with `==`,
//! and does not interpolate. No plugin worker kind has sessions. What loads and what
//! each mistake reports are the cases in `conformance/agents/`; these tests pin the IR a
//! send to a session and `session_open` lower to.

use afkd_lang::ast::DefKind;
use afkd_lang::ir::{Arg, Callee, DefRef, Expr, StmtKind};
use afkd_lang::{InstalledPlugin, Value};
use support::{assert_typecheck, build_ir, case_source, config_dir, provider};

mod support;

/// The lang-v2 §9.5 example, the case that checks it clean.
const EXAMPLE: &str = include_str!("conformance/agents/the_cards_example_validates.afkd");

/// A tree whose `daemon.afkd` is `src`, with `@test/kanban`, `@test/scribe` and
/// `@test/plain` installed.
fn tree(src: &str) -> (tempfile::TempDir, Vec<InstalledPlugin>) {
    let dir = config_dir(&[("daemon.afkd", src)]);
    let installed = vec![
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@test/scribe"),
        provider(dir.path(), "@test/plain"),
    ];
    (dir, installed)
}

fn coder() -> Expr {
    Expr::Def(DefRef {
        kind: DefKind::Agent,
        identity: "coder".into(),
    })
}

#[test]
fn a_send_on_a_session_lowers_to_a_send() {
    let (dir, installed) = tree(case_source(EXAMPLE));
    let program = build_ir(dir.path(), &installed, &[]).expect("the example lowers");
    let [review] = program.procs.as_slice() else {
        panic!("one proc: {:?}", program.procs);
    };
    let StmtKind::Let { name, value } = &review.code.body.stmts[0].kind else {
        panic!("a let: {:?}", review.code.body.stmts[0]);
    };
    assert_eq!(name, "r");
    let Expr::Send { agent, .. } = value else {
        panic!("a send: {value:?}");
    };
    assert_eq!(**agent, Expr::Local("chat".into()));
}

#[test]
fn session_open_lowers_to_the_vendor_packages_proc_under_any_import_name() {
    for (import, name) in [("", "claude"), (" as claude_agent", "claude_agent")] {
        let src = format!(
            r##"import "vendor:claude"{import}

coder :: agent(claude_agent) {{ model "opus" }}

notes :: proc() -> {name}.Session {{
  return {name}.session_open(coder, "notes — メモ ✓")
}}
"##
        )
        .replace("agent(claude_agent)", &format!("agent({name})"));
        let (dir, installed) = tree(&src);
        assert_typecheck(dir.path(), &installed, &[], "");
        let program = build_ir(dir.path(), &installed, &[]).expect("it lowers");
        let StmtKind::Return(values) = &program.procs[0].code.body.stmts[0].kind else {
            panic!("a return: {:?}", program.procs[0]);
        };
        assert_eq!(
            values.as_slice(),
            [Expr::Call {
                callee: Callee::Std {
                    ns: Some("claude"),
                    name: "session_open",
                },
                args: vec![
                    Arg {
                        name: None,
                        value: coder(),
                    },
                    Arg {
                        name: None,
                        value: Expr::Value(Value::Str("notes — メモ ✓".into())),
                    },
                ],
            }],
            "{import}"
        );
    }
}
