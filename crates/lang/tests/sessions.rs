//! A conversation is a value (reference §7.5): `claude.session(agent)` makes a new
//! one and `claude.session(agent, key=key)` resumes the one stored under `key`, each a
//! `claude.Session` that is called with a prompt as an agent is, returning a result
//! whose type each call names in brackets, or text without them. A session is a handle: it
//! is passed, returned and stored, compares with `==`, and does not interpolate. No plugin
//! worker kind has sessions. What loads and what each mistake reports are the cases in
//! `conformance/agents/`; these tests pin the IR a call of a session and `claude.session`
//! lower to, and what a file run by hand reports for a `session Per_Item` agent, which a
//! script, claiming nothing, cannot use.

use afkd_lang::ast::DefKind;
use afkd_lang::ir::{Arg, Callee, DefRef, Expr, StmtKind};
use afkd_lang::{resolve, CheckOptions, Evaluation, InstalledPlugin, Value};

use crate::support::{
    assert_text, assert_typecheck, build_ir, case_source, config_dir, env_of, load_dir_as,
    provider, rendered, with_env, TestSchemas,
};

/// The reference §7.5 example, the case that checks it clean.
const EXAMPLE: &str = include_str!("conformance/agents/the_cards_example_validates.afk");

/// A tree whose `daemon.afk` is `src`, with `@test/kanban`, `@test/scribe` and
/// `@test/plain` installed.
fn tree(src: &str) -> (tempfile::TempDir, Vec<InstalledPlugin>) {
    let dir = config_dir(&[("daemon.afk", src)]);
    let installed = vec![
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@test/scribe"),
        provider(dir.path(), "@test/plain"),
    ];
    (dir, installed)
}

/// The resolver's and checker's diagnostics for `dir`'s `daemon.afk` run by hand, in the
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
        evaluation: Evaluation::Load,
    };
    let checked = afkd_lang::check(&program, &resolved, &opts);
    rendered(&program, &program.diagnostics)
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
    let StmtKind::Match { value, .. } = &review.code.body.stmts[0].kind else {
        panic!("a match: {:?}", review.code.body.stmts[0]);
    };
    let Expr::Send { agent, .. } = value else {
        panic!("a send: {value:?}");
    };
    assert_eq!(**agent, Expr::Local("chat".into()));
}

#[test]
fn session_lowers_to_the_agent_packages_proc_under_any_import_name() {
    for (import, name) in [("", "claude"), (" as claude_agent", "claude_agent")] {
        let src = format!(
            r#"import "ai:claude"{import}

coder :: agent(claude_agent) {{ model "opus" }}

notes :: proc() -> {name}.Session {{
  return {name}.session(coder, key="notes — メモ ✓")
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
                    name: "session",
                },
                args: vec![
                    Arg {
                        name: None,
                        mutable: false,
                        value: coder(),
                    },
                    Arg {
                        name: Some("key".into()),
                        mutable: false,
                        value: Expr::Value(Value::Str("notes — メモ ✓".into())),
                    },
                ],
            }],
            "{import}"
        );
    }
}

#[test]
fn a_script_run_by_hand_takes_a_per_item_agent_only_its_services_use() {
    let (dir, installed) = tree(
        r#"import "afkd"; import "ai:claude"
import "@test/kanban"

coder :: agent(claude) {
  session Per_Item
}

notes :: agent(claude) {
  session Shared
}

main :: proc(args: list[str]) {
  jailed unconfined {
    _ = ask notes("summarise «#{args[0] ?? ""}» 日本")
  }
}

cards :: service(kanban) {
  jail unconfined
  board "https://kanban.example/b/1"; api_key "k"; token "t"; pick_from "Up for Grabs"
  on_run proc(_run: afkd.Run, card: kanban.Card) {
    _ = ask coder("groom «#{card.title}» 日本")
  }
}
"#,
    );
    assert_text(
        &by_hand(dir.path(), &installed),
        r"daemon.afk:18:1: warning: cards is a service and is skipped when the file runs as a script
cards :: service(kanban) {
^^^^^
",
    );
}

#[test]
fn a_per_item_agent_main_and_a_claimless_service_reach_is_reported_once_for_main() {
    let (dir, installed) = tree(
        r#"import "afkd"; import "svc:daily"; import "ai:claude"

coder :: agent(claude) {
  session Per_Item
}

consult :: proc(what: str) {
  _ = ask coder("remember «#{what}» ✓")
}

main :: proc() {
  jailed unconfined {
    consult("kiwi")
  }
}

nightly :: service(daily) {
  jail unconfined
  at [ "09:00" ]
  on_run proc(_run: afkd.Run) {
    consult("日本")
  }
}
"#,
    );
    assert_text(
        &by_hand(dir.path(), &installed),
        r#"daemon.afk:4:11: error: session=Per_Item needs a trigger that claims work
  session Per_Item
          ^^^^^^^^
  note: agent "coder" is used by the script's main (daemon.afk:11), and a script claims nothing
  hint: write session=Shared, or make a session with claude.session(…)
daemon.afk:17:1: warning: nightly is a service and is skipped when the file runs as a script
nightly :: service(daily) {
^^^^^^^
"#,
    );
}

#[test]
fn a_plugin_kinds_per_item_agent_in_a_script_is_told_to_share_its_session() {
    let (dir, installed) = tree(
        r#"import "@test/scribe"

writer :: agent(scribe) {
  session Per_Item
}

main :: proc(args: list[str]) {
  jailed unconfined {
    _ = ask writer("write «#{args[0] ?? ""}» in 日本語")
  }
}
"#,
    );
    assert_text(
        &by_hand(dir.path(), &installed),
        r#"daemon.afk:4:11: error: session=Per_Item needs a trigger that claims work
  session Per_Item
          ^^^^^^^^
  note: agent "writer" is used by the script's main (daemon.afk:7), and a script claims nothing
  hint: write session=Shared
"#,
    );
}
