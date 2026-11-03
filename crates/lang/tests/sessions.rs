//! A conversation is a value (lang-v2 §9.5): `claude.session_open(agent)` opens a new
//! one and `claude.session_open(agent, key)` resumes the one stored under `key`, each a
//! `claude.Session` that `<-` sends to as it sends to an agent, with the agent's reply
//! type. A session is a handle: it is passed, returned and stored, compares with `==`,
//! and does not interpolate. No plugin worker kind has sessions. What loads and what
//! each mistake reports are the cases in `conformance/agents/`; these tests pin the IR a
//! send to a session and `session_open` lower to, and what a file run by hand reports
//! for a `session per_claim` agent, which a script, claiming nothing, cannot use.

use afkd_lang::ast::DefKind;
use afkd_lang::ir::{Arg, Callee, DefRef, Expr, StmtKind};
use afkd_lang::{resolve, CheckOptions, InstalledPlugin, Value};
use support::{
    assert_text, assert_typecheck, build_ir, case_source, config_dir, env_of, load_dir_as,
    provider, rendered, with_env, TestSchemas,
};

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

/// The resolver's and checker's diagnostics for `dir`'s `daemon.afkd` run by hand, in the
/// §18.1 text form, with the plugin schemas of [`TestSchemas`].
fn by_hand(dir: &std::path::Path, installed: &[InstalledPlugin]) -> String {
    let program = load_dir_as(dir, installed, true);
    assert!(program.script, "the file runs as a script");
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(installed, &env));
    let schemas = TestSchemas::new();
    let opts = CheckOptions {
        installed,
        schemas: &schemas,
        env: &env,
    };
    let checked = afkd_lang::check(&program, &resolved, &opts);
    program.render_diagnostics()
        + &rendered(&program, &resolved.diagnostics)
        + &rendered(&program, &checked.diagnostics)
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
            r#"import "vendor:claude"{import}

coder :: agent(claude_agent) {{ model "opus" }}

notes :: proc() -> {name}.Session {{
  return {name}.session_open(coder, "notes — メモ ✓")
}}
"#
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

#[test]
fn a_script_run_by_hand_takes_a_per_claim_agent_only_its_services_use() {
    let (dir, installed) = tree(
        r#"import "core"; import "vendor:claude"
import "@test/kanban"

coder :: agent(claude) {
  session per_claim
}

notes :: agent(claude) {
  session shared
}

main :: proc(args: list[string]) {
  _ = notes <- "summarise «#{args[0]}» 日本"
}

cards :: service(kanban) {
  board "https://kanban.example/b/1"; api_key "k"; token "t"; pick_from "Up for Grabs"
  on_run proc(run: core.Run, card: kanban.Card) {
    _ = coder <- "groom «#{card.title}» 日本"
  }
}
"#,
    );
    assert_text(
        &by_hand(dir.path(), &installed),
        r"daemon.afkd:16:1: warning: cards is a service and is skipped when the file runs as a script
cards :: service(kanban) {
^^^^^
",
    );
}

#[test]
fn a_per_claim_agent_main_and_a_claimless_service_reach_is_reported_once_for_main() {
    let (dir, installed) = tree(
        r#"import "core"; import "service:daily"; import "vendor:claude"

coder :: agent(claude) {
  session per_claim
}

ask :: proc(what: string) {
  _ = coder <- "remember «#{what}» ✓"
}

main :: proc(args: list[string]) {
  ask("kiwi")
}

nightly :: service(daily) {
  at [ "09:00" ]
  on_run proc(run: core.Run) {
    ask("日本")
  }
}
"#,
    );
    assert_text(
        &by_hand(dir.path(), &installed),
        r#"daemon.afkd:4:11: error: session per_claim needs a trigger that claims work
  session per_claim
          ^^^^^^^^^
  note: agent "coder" is used by the script's main (daemon.afkd:11), and a script claims nothing
  hint: write session shared, or open a session with claude.session_open
daemon.afkd:15:1: warning: nightly is a service and is skipped when the file runs as a script
nightly :: service(daily) {
^^^^^^^
"#,
    );
}

#[test]
fn a_plugin_kinds_per_claim_agent_in_a_script_is_told_to_share_its_session() {
    let (dir, installed) = tree(
        r#"import "@test/scribe"

writer :: agent(scribe) {
  session per_claim
}

main :: proc(args: list[string]) {
  _ = writer <- "write «#{args[0]}» in 日本語"
}
"#,
    );
    assert_text(
        &by_hand(dir.path(), &installed),
        r#"daemon.afkd:4:11: error: session per_claim needs a trigger that claims work
  session per_claim
          ^^^^^^^^^
  note: agent "writer" is used by the script's main (daemon.afkd:7), and a script claims nothing
  hint: write session shared
"#,
    );
}
