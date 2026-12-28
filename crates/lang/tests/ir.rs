//! The IR of a checked program (reference §2-§15, §17.1): settings shaped by their schema
//! and evaluated at load, code with every name resolved, and a program with any error
//! giving its errors instead.

use std::fs;
use std::path::Path;

use afkd_lang::ast::{BinaryOp, DefKind};
use afkd_lang::consts::ProcRef;
use afkd_lang::fence::{build_tree, Plugins, StandIn, ENTRY_FILE};
use afkd_lang::ir::{
    Arg, Callee, Code, DefRef, Else, Expr, Iter, Kind, Origin, ParallelBody, Param, Part, Pattern,
    Place, PluginConfig, Program, Quote, SendReply, Setting, SettingValue, Settings, ShellLine,
    ShellPart, Stmt, StmtKind,
};
use afkd_lang::{Entries, Float, PluginShape, ReplyShape, ReplyStruct, Shape, ShapeField, Value};

use crate::support::{self, build_ir, companion, config_dir, provider, SettingsGet as _};

/// The environment §24's selfdev fixture reads.
const SELFDEV_ENV: [(&str, &str); 4] = [
    ("HOME", "/home/user"),
    ("KANBAN_API_KEY", "key"),
    ("KANBAN_TOKEN", "token"),
    ("GH_TOKEN", "ghp_x"),
];

/// The IR of a tree whose `daemon.afk` is `src`, under the environment `vars`.
#[track_caller]
fn ir_of(src: &str, vars: &[(&str, &str)]) -> Program {
    let dir = config_dir(&[("daemon.afk", src)]);
    match build_ir(dir.path(), &[], vars) {
        Ok(program) => program,
        Err(errors) => panic!("expected a clean build, got:\n{errors}"),
    }
}

/// The errors of a tree whose `daemon.afk` is `src`.
#[track_caller]
fn errors_of(src: &str) -> String {
    let dir = config_dir(&[("daemon.afk", src)]);
    match build_ir(dir.path(), &[], &[]) {
        Ok(program) => panic!("expected errors, built {program:#?}"),
        Err(errors) => errors,
    }
}

fn text(value: &str) -> Value {
    Value::Str(value.into())
}

/// Field `name` of local `local`.
fn field(local: &str, name: &str) -> Expr {
    Expr::Field {
        base: Box::new(Expr::Local(local.into())),
        name: name.into(),
    }
}

/// A positional argument.
fn arg(value: Expr) -> Arg {
    Arg {
        name: None,
        mutable: false,
        value,
    }
}

fn service<'p>(program: &'p Program, identity: &str) -> &'p Settings {
    let found = program
        .services
        .iter()
        .find(|s| s.origin.identity == identity);
    &found
        .unwrap_or_else(|| panic!("no service {identity}"))
        .settings
}

/// The single statement of code slot `key` of `settings`.
#[track_caller]
fn slot<'s>(settings: &'s Settings, key: &str) -> &'s [Stmt] {
    match settings.get(key) {
        Some(SettingValue::Code(code)) => &code.body.stmts,
        other => panic!("{key} is not a code slot: {other:?}"),
    }
}

/// The settings a made agent's call sets over it as it runs, by key, from `stmt`, the
/// local it is made for; it carries no list of tools.
#[track_caller]
fn made_args(stmt: &Stmt) -> Vec<(&str, &Expr)> {
    let StmtKind::Let {
        value: Expr::Agent(made),
        ..
    } = &stmt.kind
    else {
        panic!("a made agent: {stmt:?}");
    };
    assert_eq!(made.tools, None, "{stmt:?}");
    made.args
        .iter()
        .map(|arg| (arg.key.as_str(), &arg.value))
        .collect()
}

/// A literal place lowers to the value it folds to, beside the places that bind or skip.
#[test]
fn a_literal_place_lowers_to_its_value() {
    let program = ir_of(
        r"
Build :: enum { Queued, Failed(str, int) }

pick :: proc(found: result[list[str], str], build: Build) -> int {
  match build {
    Failed(_, 1) => return 9
    Failed(_why, code) => return code
    _ => { }
  }
  match found {
    Ok([ ]) => return 0
    Ok(_w) => return 1
    Err(_) => return 2
  }
}
",
        &[],
    );
    let [pick] = program.procs.as_slice() else {
        panic!("one proc: {:?}", program.procs);
    };
    let stmts = &pick.code.body.stmts;
    let StmtKind::Match { arms, .. } = &stmts[0].kind else {
        panic!("a match: {:?}", stmts[0]);
    };
    assert_eq!(
        arms[0].pattern,
        Pattern::Member {
            name: "Failed".into(),
            places: vec![Place::Skip, Place::Literal(Value::Int(1))],
        }
    );
    assert_eq!(
        arms[1].pattern,
        Pattern::Member {
            name: "Failed".into(),
            places: vec![Place::Bind("_why".into()), Place::Bind("code".into())],
        }
    );
    // The proc's last statement gives its value, so its match is a returned one.
    let StmtKind::Return(values) = &stmts[1].kind else {
        panic!("a return: {:?}", stmts[1]);
    };
    let [Expr::Match { arms, .. }] = values.as_slice() else {
        panic!("a match: {values:?}");
    };
    assert_eq!(
        arms[0].pattern,
        Pattern::Ok(Place::Literal(Value::List(vec![])))
    );
    assert_eq!(arms[1].pattern, Pattern::Ok(Place::Bind("_w".into())));
}

/// A pattern `if` lowers to the `Match` the engine already runs: its pattern runs `then`, and
/// a trailing `_` arm runs the rest of the chain, which is empty with no `else`. Where a value
/// stands it is an `Expr::Match`, and one `else if` in a plain chain is a block holding the
/// statement.
#[test]
fn a_pattern_if_lowers_to_a_match_with_a_trailing_any_arm() {
    let program = ir_of(
        r##"import "std:int"

Step :: enum { Passed, Failed(str, int) }

say :: proc(_text: str) {
}

as_statement :: proc(r: result[int, str]) {
  if Err(e) := r {
    say(e)
  }
}

as_value :: proc(r: result[int, str]) -> int {
  n := if Ok(v) := r { v } else { 0 }
  n
}

mixed :: proc(r: result[int, str], step: Step, flag: bool) {
  if flag {
    say("flag")
  } else if Failed(_, code) := step {
    say("#{int.to_str(code)}")
  } else if Ok(v) := r {
    say("#{int.to_str(v)}")
  } else {
    say("日本")
  }
}
"##,
        &[],
    );
    let body = |name: &str| {
        let found = program
            .procs
            .iter()
            .find(|p| p.origin.identity.ends_with(name));
        &found.expect("the proc is built").code.body
    };
    // As a statement: one arm for the pattern, with its name bound, and an empty `_` arm.
    let StmtKind::Match { value, arms } = &body("as_statement").stmts[0].kind else {
        panic!("a match: {:?}", body("as_statement").stmts[0]);
    };
    assert_eq!(*value, Expr::Local("r".into()));
    assert_eq!(arms.len(), 2);
    assert_eq!(arms[0].pattern, Pattern::Err(Place::Bind("e".into())));
    assert_eq!(arms[0].guard, None);
    assert_eq!(arms[0].body.stmts.len(), 1);
    assert_eq!(arms[1].pattern, Pattern::Any);
    assert_eq!(arms[1].guard, None);
    assert!(arms[1].body.stmts.is_empty(), "{:?}", arms[1].body);
    // As a value: an `Expr::Match`, the `else` in the `_` arm.
    let StmtKind::Let { value, .. } = &body("as_value").stmts[0].kind else {
        panic!("a let: {:?}", body("as_value").stmts[0]);
    };
    let Expr::Match { value, arms } = value else {
        panic!("a match value: {value:?}");
    };
    assert_eq!(**value, Expr::Local("r".into()));
    assert_eq!(arms[0].pattern, Pattern::Ok(Place::Bind("v".into())));
    assert_eq!(
        arms[0]
            .body
            .stmts
            .iter()
            .map(|s| &s.kind)
            .collect::<Vec<_>>(),
        [&StmtKind::Expr(Expr::Local("v".into()))]
    );
    assert_eq!(arms[1].pattern, Pattern::Any);
    assert_eq!(
        arms[1]
            .body
            .stmts
            .iter()
            .map(|s| &s.kind)
            .collect::<Vec<_>>(),
        [&StmtKind::Expr(Expr::Value(Value::Int(0)))]
    );
    // A plain `if` whose `else if` tests a pattern holds the statement in an `else` block,
    // and a pattern chain goes on in the `_` arm.
    let StmtKind::If(plain) = &body("mixed").stmts[0].kind else {
        panic!("an if: {:?}", body("mixed").stmts[0]);
    };
    assert_eq!(plain.cond, Expr::Local("flag".into()));
    let Some(Else::Block(block)) = &plain.else_ else {
        panic!("an else block: {:?}", plain.else_);
    };
    let [Stmt {
        kind: StmtKind::Match { value, arms },
        ..
    }] = block.stmts.as_slice()
    else {
        panic!("one match: {block:?}");
    };
    assert_eq!(*value, Expr::Local("step".into()));
    assert_eq!(
        arms[0].pattern,
        Pattern::Member {
            name: "Failed".into(),
            places: vec![Place::Skip, Place::Bind("code".into())],
        }
    );
    assert_eq!(arms[1].pattern, Pattern::Any);
    let [Stmt {
        kind: StmtKind::Match { value, arms },
        ..
    }] = arms[1].body.stmts.as_slice()
    else {
        panic!("the chain goes on in the `_` arm: {:?}", arms[1].body);
    };
    assert_eq!(*value, Expr::Local("r".into()));
    assert_eq!(arms[0].pattern, Pattern::Ok(Place::Bind("v".into())));
    assert_eq!(arms[1].pattern, Pattern::Any);
    assert_eq!(arms[1].body.stmts.len(), 1, "the last else");
}

/// A guard lowers to its condition, with the names its pattern binds in scope as locals; an
/// arm without one holds none.
#[test]
fn a_guard_lowers_to_its_condition() {
    let program = ir_of(
        r#"
pick :: proc(found: result[str, str]) -> int {
  match found {
    Ok(c) if c == "日本" => return 1
    Ok(_) => return 2
    Err(_) => return 3
  }
  0
}
"#,
        &[],
    );
    let [pick] = program.procs.as_slice() else {
        panic!("one proc: {:?}", program.procs);
    };
    let StmtKind::Match { arms, .. } = &pick.code.body.stmts[0].kind else {
        panic!("a match: {:?}", pick.code.body.stmts[0]);
    };
    assert_eq!(
        arms[0].guard,
        Some(Expr::Binary {
            op: BinaryOp::Eq,
            lhs: Box::new(Expr::Local("c".into())),
            rhs: Box::new(Expr::Value(text("日本"))),
        })
    );
    assert_eq!(arms[1].guard, None);
    assert_eq!(arms[2].guard, None);
}

/// A last arm that is a bare name no enum has as a member, and a `mut` name, lower to a
/// pattern that binds the whole value; a member's word in the last arm stays the member.
#[test]
fn a_whole_value_arm_lowers_to_a_bind() {
    let program = ir_of(
        r"
Level :: enum { Low, High }

hand_on :: proc(found: result[int, str]) -> result[int, str] {
  match found {
    Ok(v) => Ok(v + 1)
    e => e
  }
}

settle :: proc(level: Level) -> Level {
  match level {
    Low => Low
    mut other => {
      other = High
      other
    }
  }
}

last :: proc(level: Level) -> int {
  match level {
    High => 1
    Low => 0
  }
}
",
        &[],
    );
    let patterns = |name: &str| -> Vec<Pattern> {
        let proc = program
            .procs
            .iter()
            .find(|proc| proc.origin.identity == name)
            .unwrap_or_else(|| panic!("proc {name}: {:?}", program.procs));
        let Some(Stmt {
            kind: StmtKind::Return(values),
            ..
        }) = proc.code.body.stmts.last()
        else {
            panic!("a returned match: {:?}", proc.code.body.stmts);
        };
        let [Expr::Match { arms, .. }] = values.as_slice() else {
            panic!("a match: {values:?}");
        };
        arms.iter().map(|arm| arm.pattern.clone()).collect()
    };
    assert_eq!(
        patterns("hand_on"),
        [
            Pattern::Ok(Place::Bind("v".into())),
            Pattern::Bind("e".into())
        ]
    );
    assert_eq!(
        patterns("settle")[1],
        Pattern::Bind("other".into()),
        "a mut name"
    );
    assert_eq!(
        patterns("last")[1],
        Pattern::Member {
            name: "Low".into(),
            places: vec![],
        },
        "a member's word is the member"
    );
}

#[test]
fn an_ok_with_no_value_lowers_to_an_ok_of_nil_and_its_pattern_to_a_skip() {
    // A result that gives nothing is built `Ok()` and matched `Ok()`: no value is written, and
    // the IR holds the `nil` it carries and the place that takes it.
    let program = ir_of(
        r#"
tidy :: proc(dir: str) -> result[nil, str] {
  if dir == "" {
    return Err("no directory — ディレクトリなし")
  }
  Ok()
}

said :: proc(r: result[nil, str]) -> str {
  match r {
    Ok() => "done ✓"
    Err(why) => why
  }
}
"#,
        &[],
    );
    let proc_named = |name: &str| {
        program
            .procs
            .iter()
            .find(|proc| proc.origin.identity == name)
            .unwrap_or_else(|| panic!("proc {name}: {:?}", program.procs))
    };
    let stmts = &proc_named("tidy").code.body.stmts;
    let StmtKind::Return(values) = &stmts[1].kind else {
        panic!("a return: {:?}", stmts[1]);
    };
    assert_eq!(
        values.as_slice(),
        [Expr::Ok(Box::new(Expr::Value(Value::Nil)))]
    );
    let stmts = &proc_named("said").code.body.stmts;
    let StmtKind::Return(values) = &stmts[0].kind else {
        panic!("a return: {:?}", stmts[0]);
    };
    let [Expr::Match { arms, .. }] = values.as_slice() else {
        panic!("a match: {values:?}");
    };
    assert_eq!(arms[0].pattern, Pattern::Ok(Place::Skip));
}

#[test]
fn the_roadmap_task_is_a_resolved_statement_tree() {
    let program = ir_of(include_str!("fixtures/roadmap.afk"), &[]);
    let [task] = program.procs.as_slice() else {
        panic!("one proc: {:?}", program.procs);
    };
    assert_eq!(task.origin.identity, "task");
    assert_eq!(task.origin.line, 27);
    assert_eq!(
        task.code.params,
        [Param {
            name: "run".into(),
            mutable: false,
            named_only: false,
            default: None,
        }]
    );
    assert_eq!(task.code.slot_params, Vec::<Option<String>>::new());
    let stmts = &task.code.body.stmts;
    assert_eq!(stmts.len(), 3);

    // for _ in 0..<3 { match ask builder(…) { Ok(_) => { }; Err(e) => fail(…) };
    // match ask critic(…) { … }; if fs.is_file("#{run.scratch_dir}/…") { break } }
    let StmtKind::For(repeat) = &stmts[0].kind else {
        panic!("a for: {:?}", stmts[0]);
    };
    assert_eq!(repeat.binds, [None]);
    assert_eq!(
        repeat.iter,
        Iter::Range {
            lo: Expr::Value(Value::Int(0)),
            hi: Expr::Value(Value::Int(3)),
        }
    );
    let builder = DefRef {
        kind: DefKind::Agent,
        identity: "builder".into(),
    };
    let StmtKind::Match { value, arms } = &repeat.body.stmts[0].kind else {
        panic!("a match: {:?}", repeat.body.stmts[0]);
    };
    assert_eq!(
        *value,
        Expr::Send {
            agent: Box::new(Expr::Def(builder)),
            prompt: Box::new(Expr::Value(text("Implement the next item in TODO.md."))),
            settings: vec![],
            tools: None,
            reply: SendReply::Text,
        }
    );
    let patterns: Vec<&Pattern> = arms.iter().map(|arm| &arm.pattern).collect();
    assert_eq!(
        patterns,
        [
            &Pattern::Ok(Place::Skip),
            &Pattern::Err(Place::Bind("e".into()))
        ]
    );
    let StmtKind::If(check) = &repeat.body.stmts[2].kind else {
        panic!("an if: {:?}", repeat.body.stmts[2]);
    };
    let is_file = Expr::Call {
        callee: Callee::Std {
            ns: Some("fs"),
            name: "is_file",
        },
        args: vec![Arg {
            name: None,
            mutable: false,
            value: Expr::Str(vec![
                Part::Interp(field("run", "scratch_dir")),
                Part::Text("/review.ok".into()),
            ]),
        }],
    };
    assert_eq!(check.cond, is_file);
    assert_eq!(check.then.stmts[0].kind, StmtKind::Break);

    // if !fs.is_file(…) { fail("…") }
    let StmtKind::If(signed_off) = &stmts[1].kind else {
        panic!("an if: {:?}", stmts[1]);
    };
    assert!(matches!(&signed_off.cond, Expr::Unary { operand, .. } if **operand == is_file));
    assert_eq!(
        signed_off.then.stmts[0].kind,
        StmtKind::Fail(Some(Expr::Value(text("the critic never signed off"))))
    );
    assert_eq!(
        stmts[2].kind,
        StmtKind::Shell(ShellLine {
            parts: vec![ShellPart::Text("git commit -am 'automated change'".into())]
        })
    );
    assert_eq!(stmts[2].line, 42);

    // The service's slot passes its run to the proc, called by identity; its settings
    // are as written.
    let roadmap = service(&program, "roadmap");
    assert_eq!(
        slot(roadmap, "on_run")[0].kind,
        StmtKind::Expr(Expr::Call {
            callee: Callee::Proc("task".into()),
            args: vec![arg(Expr::Local("run".into()))],
        })
    );
    let keys: Vec<&str> = roadmap.entries.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(keys, ["every", "work_dir", "jail", "on_run"]);
    assert_eq!(
        roadmap.get("every"),
        Some(&SettingValue::Value(Value::Duration(30 * 60_000)))
    );
    assert_eq!(
        roadmap.get("work_dir"),
        Some(&SettingValue::Value(text("/srv/widgets")))
    );
    assert_eq!(
        roadmap.get("jail"),
        Some(&SettingValue::Ref(DefRef {
            kind: DefKind::Sandbox,
            identity: "repo_only".into(),
        }))
    );
    // No scratch dir is listed: every sandbox binds it.
    let jail = &program.sandboxes[0].settings;
    assert_eq!(
        jail.get("read_write"),
        Some(&SettingValue::Value(Value::List(vec![text(
            "/srv/widgets"
        )])))
    );
    assert_eq!(
        jail.get("network"),
        Some(&SettingValue::Value(Value::List(vec![text("localhost:*")])))
    );
}

#[test]
fn a_lone_interpolation_in_a_setting_is_its_constants_text() {
    // `model "#{MODEL}"` folds at load to the constant's text, as `model MODEL` does.
    let program = ir_of(
        r##"import "ai:claude"

MODEL :: "opus — 日本 ✓"

b :: agent(claude) {
  model "#{MODEL}"
}
"##,
        &[],
    );
    assert_eq!(
        program.agents[0].settings.get("model"),
        Some(&SettingValue::Value(text("opus — 日本 ✓")))
    );
}

#[test]
fn a_bare_member_lowers_to_its_word_beside_a_struct_of_its_spelling() {
    // `Staging` where a `Target` is expected is the member's word, a struct of that name
    // beside the enum notwithstanding, and `Ok(…)` where a result is expected builds one,
    // `Ok` a struct beside it too.
    let program = ir_of(
        r#"import "afkd"; import "svc:manual"

Staging :: struct { n: int }
Ok :: struct { lane: int }
Target :: enum { Staging, Production }

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    t: Target = Staging
    r: result[Target, str] = Ok(Staging)
    _ = [ t, Staging ]
    _ = r
  }
}
"#,
        &[],
    );
    let stmts = slot(service(&program, "site"), "on_run");
    let StmtKind::Let { value, .. } = &stmts[0].kind else {
        panic!("t: Target = Staging: {:?}", stmts[0]);
    };
    assert_eq!(value, &Expr::Value(text("Staging")));
    let StmtKind::Let { value, .. } = &stmts[1].kind else {
        panic!("r: result[Target, str] = Ok(Staging): {:?}", stmts[1]);
    };
    assert_eq!(
        value,
        &Expr::Ok(Box::new(Expr::Value(text("Staging")))),
        "{value:?}"
    );
}

#[test]
fn enum_words_stay_words_and_strings_stay_strings() {
    // A queue named `high` does not turn `effort High` into a reference to it, and a
    // constant is read where it is named.
    let program = ir_of(
        r#"import "ai:claude"

high :: queue
WORD :: "not the word"

b :: agent(claude) {
  effort          High
  permission_mode Accept_Edits
  model           WORD
}
"#,
        &[],
    );
    let agent = &program.agents[0].settings;
    assert_eq!(
        agent.get("effort"),
        Some(&SettingValue::Word("High".into()))
    );
    assert_eq!(
        agent.get("permission_mode"),
        Some(&SettingValue::Word("Accept_Edits".into()))
    );
    assert_eq!(
        agent.get("model"),
        Some(&SettingValue::Value(text("not the word")))
    );

    let program = ir_of(
        r#"import "afkd"; import "svc:monthly"

m :: service(monthly) {
  day [ 1, First_Mon, Last ]
  at  [ "09:00" ]
  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#,
        &[],
    );
    assert_eq!(
        service(&program, "m").get("day"),
        Some(&SettingValue::List(vec![
            SettingValue::Value(Value::Int(1)),
            SettingValue::Word("First_Mon".into()),
            SettingValue::Word("Last".into()),
        ]))
    );
}

#[test]
fn only_a_literal_nil_is_the_open_password() {
    let daemon = |password: &str, vars: &[(&str, &str)]| {
        let src = format!(
            "import \"std:env\"\n\nPW :: \"none\"\n\ndaemon {{\n  listen   \"127.0.0.1:8787\"\n  password {password}\n}}\n"
        );
        ir_of(&src, vars).daemon.expect("a daemon block").settings
    };
    for written in ["nil", "(nil)"] {
        assert_eq!(
            daemon(written, &[]).get("password"),
            Some(&SettingValue::Value(Value::Nil)),
            "password {written}"
        );
    }
    // Quoted, through a constant, or through the environment: a literal password.
    for (written, vars) in [
        ("\"none\"", &[][..]),
        ("PW", &[][..]),
        (
            "env.get(\"AFKD_PASSWORD\") ?? \"x\"",
            &[("AFKD_PASSWORD", "none")][..],
        ),
    ] {
        assert_eq!(
            daemon(written, vars).get("password"),
            Some(&SettingValue::Value(text("none"))),
            "password {written}"
        );
    }
}

#[test]
fn code_resolves_words_absence_and_instance_copies() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/selfdev");
    let installed = [provider(&root, "@test/kanban")];
    let dir = config_dir(&[(
        "daemon.afk",
        r#"import "afkd"; import "std:env"; import "svc:manual"

import "@test/kanban"

develop :: service(manual) {
  instances n(2)
  on_run proc(run: afkd.Run) {
    $ true
  }
}

groom :: service(kanban) {
  board     "https://kanban.example/b/1"
  api_key   "k"
  token     "t"
  pick_from "Discussion"

  on_claim proc(card: kanban.Card) {
    _ = kanban.move_to(card, "In Progress", at=Top)
    _ = kanban.move_to(card, "In Progress", at=Bottom)
  }
  on_run proc(_: afkd.Run, card: kanban.Card) {
    label := env.get("AFKD_LABEL") ?? "ラベル"
    other := env.get("AFKD_OTHER") ?? "d"
    _empty := env.get("AFKD_EMPTY") ?? "d"
    _ = afkd.stop(develop.1.name)
    $ echo #{label} #{other}
  }
}
"#,
    )]);
    let program = build_ir(
        dir.path(),
        &installed,
        &[("AFKD_OTHER", "set"), ("AFKD_EMPTY", "")],
    )
    .unwrap_or_else(|errors| panic!("expected a clean build, got:\n{errors}"));
    let groom = service(&program, "groom");
    assert_eq!(
        program.services[1].kind,
        Kind::Plugin {
            install: "@test/kanban".into(),
            kind: "card".into(),
        }
    );
    let move_to = |at: Expr| {
        StmtKind::Discard(Expr::Call {
            callee: Callee::Plugin {
                install: "@test/kanban".into(),
                action: "move_to".into(),
            },
            args: vec![
                arg(Expr::Local("card".into())),
                arg(Expr::Value(text("In Progress"))),
                Arg {
                    name: Some("at".into()),
                    mutable: false,
                    value: at,
                },
            ],
        })
    };
    // `on_claim` runs before the run, so it is passed the card alone; `_` keeps the
    // place of a parameter it skips.
    let passed = |key: &str| match groom.get(key) {
        Some(SettingValue::Code(Code {
            slot_params,
            passed_run,
            ..
        })) => (slot_params.clone(), *passed_run),
        other => panic!("{key} is not a code slot: {other:?}"),
    };
    assert_eq!(passed("on_claim"), (vec![Some("card".to_owned())], false));
    assert_eq!(
        passed("on_run"),
        (vec![None, Some("card".to_owned())], true)
    );
    let claim = slot(groom, "on_claim");
    // An enum value is its member's name.
    assert_eq!(claim[0].kind, move_to(Expr::Value(text("Top"))));
    assert_eq!(claim[1].kind, move_to(Expr::Value(text("Bottom"))));

    let body = slot(groom, "on_run");
    // In code a variable is read when the line runs, not at load.
    let coalesce = |var: &str, rhs: &str| Expr::Binary {
        op: BinaryOp::Coalesce,
        lhs: Box::new(Expr::EnvGet(Box::new(Expr::Value(text(var))))),
        rhs: Box::new(Expr::Value(text(rhs))),
    };
    for (stmt, (name, var, rhs)) in body.iter().zip([
        ("label", "AFKD_LABEL", "ラベル"),
        ("other", "AFKD_OTHER", "d"),
        ("_empty", "AFKD_EMPTY", "d"),
    ]) {
        assert_eq!(
            stmt.kind,
            StmtKind::Let {
                name: name.into(),
                value: coalesce(var, rhs),
            }
        );
    }
    assert_eq!(
        body[3].kind,
        StmtKind::Discard(Expr::Call {
            callee: Callee::Std {
                ns: Some("afkd"),
                name: "stop",
            },
            args: vec![Arg {
                name: None,
                mutable: false,
                value: Expr::Field {
                    base: Box::new(Expr::Def(DefRef {
                        kind: DefKind::Service,
                        identity: "develop.1".into(),
                    })),
                    name: "name".into(),
                },
            }],
        })
    );
    assert_eq!(
        body[4].kind,
        StmtKind::Shell(ShellLine {
            parts: vec![
                ShellPart::Text("echo ".into()),
                ShellPart::Interp {
                    value: Expr::Local("label".into()),
                    quote: Quote::Bare,
                },
                ShellPart::Text(" ".into()),
                ShellPart::Interp {
                    value: Expr::Local("other".into()),
                    quote: Quote::Bare,
                },
            ]
        })
    );
}

#[test]
fn the_selfdev_tree_builds_with_its_packages_and_plugin() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/selfdev");
    let installed = [provider(&root, "@test/kanban")];
    let program = build_ir(&root, &installed, &SELFDEV_ENV)
        .unwrap_or_else(|errors| panic!("expected a clean build, got:\n{errors}"));
    let queues: Vec<&str> = program
        .queues
        .iter()
        .map(|q| q.origin.identity.as_str())
        .collect();
    assert_eq!(queues, ["shared.develop", "shared.discuss"]);
    let develop = service(&program, "selfdev.develop");
    assert_eq!(program.services[0].origin.package, "selfdev");
    assert_eq!(
        develop.get("queue"),
        Some(&SettingValue::Ref(DefRef {
            kind: DefKind::Queue,
            identity: "shared.develop".into(),
        }))
    );
    assert_eq!(
        develop.get("every"),
        Some(&SettingValue::Jitter(
            Value::Duration(60_000),
            Value::Duration(180_000)
        ))
    );
    assert_eq!(
        develop.get("api_key"),
        Some(&SettingValue::Value(text("key")))
    );
    // `"#{HOME}/.cargo/"`, `HOME` read with `env.get`, folds at load.
    let jail = &program.sandboxes[0].settings;
    let Some(SettingValue::Value(Value::List(binds))) = jail.get("read_write") else {
        panic!("read_write is a list: {jail:?}");
    };
    assert_eq!(binds[3], text("/home/user/.cargo/"));
    // `session Per_Item` is the enum word.
    let discusser = program
        .agents
        .iter()
        .find(|a| a.origin.identity == "selfdev.discusser")
        .expect("the discusser agent");
    assert_eq!(
        discusser.settings.get("session"),
        Some(&SettingValue::Word("Per_Item".into()))
    );
    // Each slot names everything its kind passes: the run, except to `on_claim`, which
    // runs before it.
    let code = |settings: &Settings, key: &str| match settings.get(key) {
        Some(SettingValue::Code(code)) => (code.slot_params.clone(), code.passed_run),
        other => panic!("{key} is not a code slot: {other:?}"),
    };
    let slot_params = |settings: &Settings, key: &str| code(settings, key).0;
    let named = |names: &[&str]| -> Vec<Option<String>> {
        names.iter().map(|n| Some(n.to_string())).collect()
    };
    assert_eq!(code(develop, "on_claim"), (named(&["card"]), false));
    assert_eq!(
        code(develop, "on_done"),
        (named(&["_run", "card", "outcome"]), true)
    );
    assert_eq!(code(develop, "on_run"), (named(&["run", "_card"]), true));
    let discuss = service(&program, "selfdev.discuss");
    assert_eq!(slot_params(discuss, "on_run"), named(&["_run", "_card"]));
    // A post-run hook reads its outcome and passes its card, both slot parameters.
    let StmtKind::Match {
        value: Expr::Call { args, .. },
        ..
    } = &slot(develop, "on_done")[1].kind
    else {
        panic!("a match on a call");
    };
    assert_eq!(args[0], arg(Expr::Local("card".into())));
    let Expr::Str(parts) = &args[1].value else {
        panic!("an interpolated string: {:?}", args[1]);
    };
    assert_eq!(
        parts[1],
        Part::Interp(Expr::Call {
            callee: Callee::Std {
                ns: Some("duration"),
                name: "to_str",
            },
            args: vec![arg(field("outcome", "duration"))],
        })
    );
    let [prompt] = program
        .procs
        .iter()
        .filter(|p| p.origin.identity == "selfdev.discuss_task")
        .collect::<Vec<_>>()[..]
    else {
        panic!("one discuss_task");
    };
    assert_eq!(prompt.origin.package, "selfdev");
}

#[test]
fn a_package_imported_under_as_keeps_its_identity() {
    // The checker and the IR builder read `acme_client` as the resolver does: package
    // `clients/acme`, whose identities are `clients/acme.<name>` whatever the file imports
    // it as.
    let dir = config_dir(&[
        (
            "daemon.afk",
            r#"import "afkd"; import "svc:manual"
import "clients/acme" as acme_client

hello :: service(manual) {
  queue acme_client.lane
  on_run proc(run: afkd.Run) {
    acme_client.deploy("main 日本 — #{acme_client.REGION}")
  }
}
"#,
        ),
        (
            "clients/acme/acme.afk",
            r#"import "afkd"; import "svc:manual"

REGION :: "東京"

lane :: queue

deploy :: proc(target: str) {
  $ echo deploying #{target}
}

beat :: service(manual) {
  queue lane
  on_run proc(run: afkd.Run) {
    deploy("beat")
  }
}
"#,
        ),
    ]);
    let program = build_ir(dir.path(), &[], &[])
        .unwrap_or_else(|errors| panic!("expected a clean build, got:\n{errors}"));
    let beat = service(&program, "clients/acme.beat");
    let hello = service(&program, "hello");
    let lane = Some(&SettingValue::Ref(DefRef {
        kind: DefKind::Queue,
        identity: "clients/acme.lane".into(),
    }));
    assert_eq!(hello.get("queue"), lane);
    assert_eq!(beat.get("queue"), lane);
    let on_run = format!("{:?}", slot(hello, "on_run"));
    assert!(on_run.contains("\"clients/acme.deploy\""), "{on_run}");
    assert!(on_run.contains("東京"), "{on_run}");
    assert!(!on_run.contains("acme_client"), "{on_run}");
}

#[test]
fn a_queue_place_builds_as_its_lane_and_its_arguments_at_load() {
    // The lane by identity, reached through its package as any member is, then each named
    // argument's value at load, in the order written: a level as its word, written bare or
    // in full, and a weight as an int, a constant's read through.
    let dir = config_dir(&[
        (
            "daemon.afk",
            r#"import "afkd"; import "svc:manual"
import "ops"

HEAVY :: 99

builder :: service(manual) {
  queue ops.heavy(priority=High, weight=HEAVY)
  on_run proc(run: afkd.Run) { }
}

tidy :: service(manual) {
  queue ops.heavy(weight=2, priority=afkd.Priority.Low)
  on_run proc(run: afkd.Run) { }
}

docs :: service(manual) {
  queue ops.heavy
  on_run proc(run: afkd.Run) { }
}
"#,
        ),
        ("ops/ops.afk", "heavy :: queue { capacity 2 }\n"),
    ]);
    let program = build_ir(dir.path(), &[], &[])
        .unwrap_or_else(|errors| panic!("expected a clean build, got:\n{errors}"));
    let lane = DefRef {
        kind: DefKind::Queue,
        identity: "ops.heavy".into(),
    };
    let place = |args: &[(&str, Value)]| {
        let args = args.iter().map(|(n, v)| ((*n).to_owned(), v.clone()));
        SettingValue::Place(lane.clone(), args.collect())
    };
    assert_eq!(
        service(&program, "builder").get("queue"),
        Some(&place(&[
            ("priority", Value::Str("High".into())),
            ("weight", Value::Int(99)),
        ]))
    );
    assert_eq!(
        service(&program, "tidy").get("queue"),
        Some(&place(&[
            ("weight", Value::Int(2)),
            ("priority", Value::Str("Low".into())),
        ]))
    );
    assert_eq!(
        service(&program, "docs").get("queue"),
        Some(&SettingValue::Ref(lane.clone()))
    );
}

#[test]
fn every_installed_companion_and_configured_provider_is_an_item() {
    // One companion with a schema and a file, one with a file but no schema, one with
    // neither, a provider with no schema and one with a schema and a file, installed out
    // of name order.
    let dir = config_dir(&[
        ("daemon.afk", "\n"),
        (
            "plugins/@examples/web_ui.afk",
            "// ~/.config/afkd/plugins/@examples/web_ui.afk\nport  8080\n\ntheme Dark\ntoken env.get(\"WEB_UI_TOKEN\") ?? \"REPLACE_ME\"\n",
        ),
        ("plugins/@local/quiet.afk", "volume 3\n"),
        (
            "plugins/@local/tracker.afk",
            "// 看板 tracker\ntoken  env.get(\"TRACKER_TOKEN\") ?? \"REPLACE_ME\"\nboards [\"看板 one\", \"two words\"]\nrefresh 1m\n",
        ),
    ]);
    let installed = [
        companion(dir.path(), "@local/quiet"),
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@local/tracker"),
        companion(dir.path(), "@examples/web_ui"),
        companion(dir.path(), "@acme/bare"),
    ];
    let program = build_ir(
        dir.path(),
        &installed,
        &[
            ("WEB_UI_TOKEN", "d6f1c0de-web-ui — 監視"),
            ("TRACKER_TOKEN", "tok \"q\" — トークン"),
        ],
    )
    .unwrap_or_else(|errors| panic!("expected a clean build, got:\n{errors}"));
    let setting = |key: &str, value: SettingValue, line: usize| Setting {
        key: key.into(),
        value,
        line,
    };
    assert_eq!(
        program.companions,
        [
            PluginConfig {
                install: "@acme/bare".into(),
                settings: Settings::default(),
            },
            PluginConfig {
                install: "@examples/web_ui".into(),
                settings: Settings {
                    entries: vec![
                        setting("port", SettingValue::Value(Value::Int(8080)), 2),
                        setting("theme", SettingValue::Word("Dark".into()), 4),
                        setting(
                            "token",
                            SettingValue::Value(text("d6f1c0de-web-ui — 監視")),
                            5,
                        ),
                    ],
                },
            },
            // Its file was warned about and is ignored: it has no schema to read it by.
            PluginConfig {
                install: "@local/quiet".into(),
                settings: Settings::default(),
            },
        ]
    );
    // A provider is one only with a schema: `@test/kanban` declares none.
    assert_eq!(
        program.provider_configs,
        [PluginConfig {
            install: "@local/tracker".into(),
            settings: Settings {
                entries: vec![
                    setting(
                        "token",
                        SettingValue::Value(text("tok \"q\" — トークン")),
                        2,
                    ),
                    setting(
                        "boards",
                        SettingValue::Value(Value::List(vec![text("看板 one"), text("two words")])),
                        3,
                    ),
                    setting("refresh", SettingValue::Value(Value::Duration(60_000)), 4),
                ],
            },
        }]
    );
}

#[test]
fn a_settings_file_reads_set_empty_and_unset_variables() {
    // A companion's file reads `env.get` through its own checker: empty is "", not unset,
    // and only an unset one falls back, to a literal, or to a `fail(…)` that fails the load.
    let build = |fallback: &str, vars: &[(&str, &str)]| {
        let dir = config_dir(&[
            ("daemon.afk", "\n"),
            (
                "plugins/@examples/web_ui.afk",
                &format!(
                    "// 監視 — the token may be emptied\ntoken env.get(\"WEB_UI_TOKEN\") ?? {fallback}\n"
                ),
            ),
        ]);
        let installed = [companion(dir.path(), "@examples/web_ui")];
        build_ir(dir.path(), &installed, vars)
    };
    let token = |fallback: &str, vars: &[(&str, &str)]| {
        let program = build(fallback, vars)
            .unwrap_or_else(|errors| panic!("expected a clean build, got:\n{errors}"));
        assert_eq!(program.companions[0].install, "@examples/web_ui");
        program.companions[0].settings.clone()
    };
    let required = "fail(\"WEB_UI_TOKEN is unset — 監視\")";
    for (fallback, vars, read) in [
        (
            "\"REPLACE_ME\"",
            &[("WEB_UI_TOKEN", "d6f1 — 監視\t✓")][..],
            "d6f1 — 監視\t✓",
        ),
        ("\"REPLACE_ME\"", &[("WEB_UI_TOKEN", "")][..], ""),
        ("\"REPLACE_ME\"", &[][..], "REPLACE_ME"),
        (
            required,
            &[("WEB_UI_TOKEN", "d6f1 — 監視\t✓")][..],
            "d6f1 — 監視\t✓",
        ),
        (required, &[("WEB_UI_TOKEN", "")][..], ""),
    ] {
        assert_eq!(
            token(fallback, vars).entries,
            [Setting {
                key: "token".into(),
                value: SettingValue::Value(text(read)),
                line: 2,
            }],
            "{fallback} {vars:?}"
        );
    }
    let errors = build(required, &[]).expect_err("an unset token fails the load");
    assert_eq!(
        errors
            .lines()
            .filter(|l| l.contains(": error: "))
            .collect::<Vec<_>>(),
        ["plugins/@examples/web_ui.afk:2:34: error: failed at load: WEB_UI_TOKEN is unset — 監視"],
        "{errors}"
    );
}

#[test]
fn math_sum_lowers_with_its_zero() {
    // A list at run time carries no item type, so each `math.sum` is lowered with the zero
    // an empty list sums to, `0.0` for a `list[float]`, through whatever name the file
    // binds `std:math` as (§14.15). `math.min` takes no zero: an empty list fails it.
    for (import, ns) in [("", "math"), (" as numbers", "numbers")] {
        let src = format!(
            r#"import "std:math"{import}
import "std:float"
import "std:int"

totals :: proc(oere: list[int], kronor: list[float]) {{
  a := {ns}.sum(oere)
  b := {ns}.sum(kronor)
  c := {ns}.min(kronor)
  $ echo #{{int.to_str(a)}} #{{float.to_str(b)}} #{{float.to_str(c)}} — 日本 ✓
}}
"#
        );
        let program = ir_of(&src, &[]);
        let calls: Vec<(&str, &Callee, &[Arg])> = program.procs[0].code.body.stmts[..3]
            .iter()
            .map(|stmt| match &stmt.kind {
                StmtKind::Let {
                    name,
                    value: Expr::Call { callee, args },
                } => (name.as_str(), callee, args.as_slice()),
                other => panic!("a call bound to a local: {other:?}"),
            })
            .collect();
        let zero = |value| Arg {
            name: Some("zero".into()),
            mutable: false,
            value: Expr::Value(value),
        };
        let local = |name: &str| arg(Expr::Local(name.into()));
        let math = |name| Callee::Std {
            ns: Some("math"),
            name,
        };
        assert_eq!(
            calls,
            [
                (
                    "a",
                    &math("sum"),
                    [local("oere"), zero(Value::Int(0))].as_slice()
                ),
                (
                    "b",
                    &math("sum"),
                    &[local("kronor"), zero(Value::Float(Float::from_int(0)))]
                ),
                ("c", &math("min"), &[local("kronor")]),
            ],
            "{src}"
        );
    }
}

#[test]
fn a_fallback_on_a_dropped_result_lowers_as_one_on_nil() {
    // `ok(r) ?? 0` drops an `Err` where it shows (§3.5): the call of `ok` is the left side of
    // a `??` that falls back on `nil` alone, as it does on a `T?`, a `result[T, E]?` among
    // them, which keeps a result whole.
    let program = ir_of(
        r#"import "std:int"

lanes :: proc(r: result[int, str], maybe: result[int, str]?, n: int?) {
  a := ok(r) ?? 0
  b := maybe ?? Err("no lane — 車線なし")
  c := n ?? 1
  $ echo #{int.to_str(a)} #{int.to_str(ok(b) ?? 2)} #{int.to_str(c)}
}
"#,
        &[],
    );
    let values: Vec<&Expr> = program.procs[0].code.body.stmts[..3]
        .iter()
        .map(|stmt| match &stmt.kind {
            StmtKind::Let { value, .. } => value,
            other => panic!("a local's value: {other:?}"),
        })
        .collect();
    let local = |name: &str| Box::new(Expr::Local(name.into()));
    let value = |value| Box::new(Expr::Value(value));
    assert_eq!(
        values,
        [
            &Expr::Binary {
                op: BinaryOp::Coalesce,
                lhs: Box::new(Expr::Call {
                    callee: Callee::Std {
                        ns: None,
                        name: "ok",
                    },
                    args: vec![arg(Expr::Local("r".into()))],
                }),
                rhs: value(Value::Int(0)),
            },
            &Expr::Binary {
                op: BinaryOp::Coalesce,
                lhs: local("maybe"),
                rhs: Box::new(Expr::Err(value(text("no lane — 車線なし")))),
            },
            &Expr::Binary {
                op: BinaryOp::Coalesce,
                lhs: local("n"),
                rhs: value(Value::Int(1)),
            },
        ]
    );
}

#[test]
fn a_pipe_builds_the_code_of_the_call_written_out() {
    // A pipe is the call written out (§6.8), so a tree that pipes builds every proc's code
    // as the tree that writes the calls out does, each form on the same line in both.
    const TREE: &str = r##"import "std:int"; import "std:str"

label :: proc(name: str, n: int, ~sep: str = ": ") -> str {
  "#{name}#{sep}#{int.to_str(n)}"
}

go :: proc(x: str, lines: list[str]) -> str {
  a := FORM0
  b := FORM1
  c := FORM2
  n := match FORM3 {
    Ok(kib) => kib
    Err(_) => 0
  }
  "#{a} #{b} #{c} #{int.to_str(n)}"
}
"##;
    let procs = |forms: [&str; 4]| {
        let mut src = TREE.to_owned();
        for (i, form) in forms.iter().enumerate() {
            src = src.replace(&format!("FORM{i}"), form);
        }
        let program = ir_of(&src, &[]);
        assert_eq!(program.procs.len(), 2, "{:?}", program.procs);
        program
            .procs
            .into_iter()
            .map(|mut proc| {
                proc.code.strip_lines();
                (proc.origin.identity, proc.code)
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        procs([
            "x |> str.trim",
            "x |> label(3, sep=\" — 日本\")",
            "x |> str.upper",
            "(lines[1] ?? \"\") |> str.trim |> int.from_str",
        ]),
        procs([
            "str.trim(x)",
            "label(x, 3, sep=\" — 日本\")",
            "str.upper(x)",
            "int.from_str(str.trim(lines[1] ?? \"\"))",
        ])
    );
}

/// A field of a reply shape with no description.
fn shape_field(name: &str, shape: Shape) -> ShapeField {
    ShapeField {
        name: name.into(),
        shape,
        description: None,
    }
}

/// The shape of `Level :: enum { Low, High }`, with no description.
fn levels() -> Shape {
    Shape::Enum {
        members: vec!["Low".into(), "High".into()],
        description: None,
    }
}

#[test]
fn json_decode_lowers_to_its_shape() {
    // The IR builder has no types, so a `json.decode` lowers to its text and the shape of
    // the type it names, which the checker kept, through whatever name the file binds
    // `std:json` as (§14.10). No expression stands for the type.
    for (import, ns) in [("", "json"), (" as j", "j")] {
        let src = format!(
            r#"import "std:json"{import}

Level :: enum {{ Low, High }}
Row :: struct {{ name: str, level: Level, note: str?, tags: map[str, int] }}

read :: proc(text: str) {{
  _rows := {ns}.decode[list[Row]](text)
  _maybe := {ns}.decode[Row?]("null — 日本 ✓")
}}
"#
        );
        let program = ir_of(&src, &[]);
        let decoded: Vec<(&Expr, &ReplyShape)> = program.procs[0].code.body.stmts[..2]
            .iter()
            .map(|stmt| match &stmt.kind {
                StmtKind::Let {
                    value: Expr::JsonDecode { text, shape },
                    ..
                } => (&**text, &**shape),
                other => panic!("a decode bound to a local: {other:?}"),
            })
            .collect();
        let row = ReplyStruct {
            name: "Row".into(),
            def: "Row".into(),
            description: None,
            fields: vec![
                shape_field("name", Shape::String),
                shape_field("level", levels()),
                shape_field("note", Shape::Optional(Box::new(Shape::String))),
                shape_field(
                    "tags",
                    Shape::Map(Box::new(Shape::String), Box::new(Shape::Int)),
                ),
            ],
        };
        assert_eq!(
            decoded,
            [
                (
                    &Expr::Local("text".into()),
                    &ReplyShape {
                        shown: "list[Row]".into(),
                        root: Shape::List(Box::new(Shape::Struct(0))),
                        structs: vec![row.clone()],
                        enums: Vec::new(),
                    }
                ),
                (
                    &Expr::Value(text("null — 日本 ✓")),
                    &ReplyShape {
                        shown: "Row?".into(),
                        root: Shape::Optional(Box::new(Shape::Struct(0))),
                        structs: vec![row],
                        enums: Vec::new(),
                    }
                ),
            ],
            "{src}"
        );
    }
}

#[test]
fn json_decode_without_brackets_lowers_to_the_declared_locals_shape() {
    // A `json.decode` without brackets reads the type the local it goes to through `ok` and
    // `??` declares (§14.10), so it lowers to that type's shape, as the bracket form does:
    // the IR builder has no types, so the shape is what decodes the text.
    let src = r#"import "std:json"

read :: proc(text: str) {
  _rows: list[str] = ok(json.decode(text)) ?? [ ]
  _same := ok(json.decode[list[str]]("[\"夜間\", \"Zoë 🦀\"]")) ?? [ ]
}
"#;
    let program = ir_of(src, &[]);
    let shapes: Vec<&ReplyShape> = program.procs[0].code.body.stmts[..2]
        .iter()
        .map(|stmt| match &stmt.kind {
            StmtKind::Let {
                value: Expr::Binary { lhs, .. },
                ..
            } => match &**lhs {
                Expr::Call {
                    callee:
                        Callee::Std {
                            ns: None,
                            name: "ok",
                        },
                    args,
                } => match &args[0].value {
                    Expr::JsonDecode { shape, .. } => &**shape,
                    other => panic!("a decode in the ok: {other:?}"),
                },
                other => panic!("an ok on the left of ??: {other:?}"),
            },
            other => panic!("a ?? bound to a local: {other:?}"),
        })
        .collect();
    let list = ReplyShape {
        shown: "list[str]".into(),
        root: Shape::List(Box::new(Shape::String)),
        structs: Vec::new(),
        enums: Vec::new(),
    };
    assert_eq!(shapes, [&list, &list], "{src}");
}

#[test]
fn a_local_described_struct_lowers_with_its_descriptions() {
    // A struct and an enum declared in a proc's body (§4.4) are described by the `///`
    // lines above them as a top-level one is, and the shape a `json.decode` lowers to
    // carries the descriptions; a `//` comment over a field gives it none.
    let src = r#"import "std:json"

read :: proc(text: str) {
  /// How bad a row is.
  Level :: enum { Low, High }
  /// One row of the report — 日本 ✓.
  Row :: struct {
    /// The row's title.
    title: str,
    /// How bad it is.
    level: Level,
    // A note, if any.
    note: str?,
  }
  _rows := json.decode[list[Row]](text)
}
"#;
    let program = ir_of(src, &[]);
    let shape = program.procs[0]
        .code
        .body
        .stmts
        .iter()
        .find_map(|stmt| match &stmt.kind {
            StmtKind::Let {
                value: Expr::JsonDecode { shape, .. },
                ..
            } => Some(&**shape),
            _ => None,
        })
        .expect("a decode bound to a local");
    let described = |text: &str| Some(text.to_owned());
    let row = ReplyStruct {
        name: "Row".into(),
        def: "Row".into(),
        fields: vec![
            ShapeField {
                name: "title".into(),
                shape: Shape::String,
                description: described("The row's title."),
            },
            ShapeField {
                name: "level".into(),
                shape: Shape::Enum {
                    members: vec!["Low".into(), "High".into()],
                    description: described("How bad a row is."),
                },
                description: described("How bad it is."),
            },
            shape_field("note", Shape::Optional(Box::new(Shape::String))),
        ],
        description: described("One row of the report — 日本 ✓."),
    };
    assert_eq!(
        shape,
        &ReplyShape {
            shown: "list[Row]".into(),
            root: Shape::List(Box::new(Shape::Struct(0))),
            structs: vec![row],
            enums: Vec::new(),
        },
        "{src}"
    );
}

#[test]
fn json_encode_lowers_to_its_shape() {
    // The IR builder has no types, so a `json.encode` lowers to its value, its `indent` as
    // passed and the shape of the value's type, which the checker kept, through whatever
    // name the file binds `std:json` as (§14.10). The struct's fields keep their declared
    // order, which is not byte-wise.
    for (import, ns) in [("", "json"), (" as j", "j")] {
        let src = format!(
            r#"import "std:json"{import}

Level :: enum {{ Low, High }}
Row :: struct {{ title: str, id: int, level: Level, note: str? }}

write :: proc(row: Row) {{
  _flat := {ns}.encode(row)
  _pretty := {ns}.encode([ "日本 ✓" ], indent=true)
}}
"#
        );
        let program = ir_of(&src, &[]);
        let encoded: Vec<(&Expr, Option<&Expr>, &ReplyShape)> = program.procs[0].code.body.stmts
            [..2]
            .iter()
            .map(|stmt| match &stmt.kind {
                StmtKind::Let {
                    value:
                        Expr::JsonEncode {
                            value,
                            indent,
                            shape,
                        },
                    ..
                } => (&**value, indent.as_deref(), &**shape),
                other => panic!("an encode bound to a local: {other:?}"),
            })
            .collect();
        let row = ReplyStruct {
            name: "Row".into(),
            def: "Row".into(),
            description: None,
            fields: vec![
                shape_field("title", Shape::String),
                shape_field("id", Shape::Int),
                shape_field("level", levels()),
                shape_field("note", Shape::Optional(Box::new(Shape::String))),
            ],
        };
        assert_eq!(
            encoded,
            [
                (
                    &Expr::Local("row".into()),
                    None,
                    &ReplyShape {
                        shown: "Row".into(),
                        root: Shape::Struct(0),
                        structs: vec![row],
                        enums: Vec::new(),
                    }
                ),
                (
                    &Expr::List(vec![Expr::Value(text("日本 ✓"))]),
                    Some(&Expr::Value(Value::Bool(true))),
                    &ReplyShape {
                        shown: "list[str]".into(),
                        root: Shape::List(Box::new(Shape::String)),
                        structs: vec![],
                        enums: Vec::new(),
                    }
                ),
            ],
            "{src}"
        );
    }
}

#[test]
fn env_get_folds_in_a_setting_and_stays_a_read_in_code() {
    // A setting and a parameter default are evaluated at load, so `env.get` reads then;
    // in code it is read when the line runs.
    let src = r#"import "afkd"; import "std:env"; import "svc:manual"

notify :: proc(repo: str, p := env.get("AFKD_U") ?? "x") {
  h := env.get("HOOK_#{repo}")
  $ echo #{h ?? p}
}

site :: service(manual) {
  env { GREETING: env.get("AFKD_A") ?? "d", EMPTY: env.get("AFKD_E") ?? "d" }
  on_run proc(run: afkd.Run) {
    notify("ウェブ")
  }
}
"#;
    let greeting = |program: &Program| match service(program, "site").get("env") {
        Some(SettingValue::Value(Value::Map(env))) => env.clone(),
        other => panic!("env is a map: {other:?}"),
    };
    let set = ir_of(src, &[("AFKD_A", "ウェブ ✓ 日本"), ("AFKD_E", "")]);
    let env = greeting(&set);
    assert_eq!(env.get("GREETING"), Some(&text("ウェブ ✓ 日本")));
    assert_eq!(env.get("EMPTY"), Some(&text("")));
    let unset = ir_of(src, &[]);
    let env = greeting(&unset);
    assert_eq!(env.get("GREETING"), Some(&text("d")));
    assert_eq!(env.get("EMPTY"), Some(&text("d")));

    let notify = &unset.procs[0].code;
    assert_eq!(notify.params[1].default, Some(text("x")));
    assert_eq!(
        notify.body.stmts[0].kind,
        StmtKind::Let {
            name: "h".into(),
            value: Expr::EnvGet(Box::new(Expr::Str(vec![
                Part::Text("HOOK_".into()),
                Part::Interp(Expr::Local("repo".into())),
            ]))),
        }
    );
}

#[test]
fn a_default_and_a_local_constant_hold_what_a_proc_gave() {
    // A default and a local constant that call a proc hold what it gave at load, on this
    // machine and in this environment, where code reads them.
    let program = ir_of(
        r##"import "std:env"; import "std:int"; import "std:os"

/// This machine, and the repo it keeps.
///
/// Returns the host's name and the repo's dir, joined by a colon.
host_repo :: proc() -> str {
  "#{os.hostname()}:#{env.get("REPO_DIR") ?? "/srv/app"}"
}

greet :: proc(name := host_repo(), ~tries := len([ 1, 2 ])) -> str {
  "#{name} x#{int.to_str(tries)}"
}

tag :: proc() -> str {
  LABEL :: host_repo()
  note :: proc(by := host_repo()) -> str {
    by
  }
  "#{LABEL} #{note()}"
}
"##,
        &[("REPO_DIR", "/srv/日本 ✓")],
    );
    let code = |identity: &str| {
        let found = program.procs.iter().find(|p| p.origin.identity == identity);
        &found.unwrap_or_else(|| panic!("no proc {identity}")).code
    };
    let gave = text("build-01:/srv/日本 ✓");
    let defaults = |identity: &str| -> Vec<Option<Value>> {
        let params = code(identity).params.iter();
        params.map(|param| param.default.clone()).collect()
    };
    assert_eq!(defaults("greet"), [Some(gave.clone()), Some(Value::Int(2))]);
    assert_eq!(defaults("tag::note"), [Some(gave.clone())]);
    let [tail] = code("tag").body.stmts.as_slice() else {
        panic!("tag is one statement: {:?}", code("tag").body);
    };
    assert_eq!(
        tail.kind,
        StmtKind::Return(vec![Expr::Str(vec![
            Part::Interp(Expr::Value(gave)),
            Part::Text(" ".into()),
            Part::Interp(Expr::Call {
                callee: Callee::Proc("tag::note".into()),
                args: vec![],
            }),
        ])])
    );
}

#[test]
fn a_setting_reads_a_constant_key_with_brackets() {
    // A settings line reads a constant's key with brackets and its fallback (§4.3), in an
    // interpolation too, and folds to the key's value.
    let program = ir_of(
        r##"import "afkd"; import "svc:manual"

SITES :: { blog: "/srv/ブログ 📝 — 日本", "web-ui": "/srv/ui" }

bracketed :: service(manual) {
  work_dir SITES["blog"] ?? "/srv"
  on_run proc(run: afkd.Run) { }
}

interpolated :: service(manual) {
  work_dir "#{SITES["blog"] ?? "/srv"}/x"
  on_run proc(run: afkd.Run) { }
}
"##,
        &[],
    );
    let work_dir = |identity: &str| match service(&program, identity).get("work_dir") {
        Some(SettingValue::Value(value)) => value.clone(),
        other => panic!("{identity}'s work_dir is a value: {other:?}"),
    };
    assert_eq!(work_dir("bracketed"), text("/srv/ブログ 📝 — 日本"));
    assert_eq!(work_dir("interpolated"), text("/srv/ブログ 📝 — 日本/x"));
}

#[test]
fn slot_parameters_are_locals_and_a_listed_scratch_dir_is_dropped() {
    let program = ir_of(
        r##"import "afkd"; import "svc:fswatch"

BASE :: "/srv/ünïcödé"

work_jail :: jail {
  read_write [ "#{BASE}/runs", run.scratch_dir, "/tmp/日本" ]
  read_only  [ run.scratch_dir ]
}

w :: service(fswatch) {
  paths    [ "src" ]
  work_dir "#{BASE}/日本"
  jail     work_jail
  on_run proc(run: afkd.Run, changes: list[str]) {
    for c in changes {
      $ echo #{run.id} #{c} → 本番
    }
  }
  on_stop proc() {
    $ true
  }
}
"##,
        &[],
    );
    let w = service(&program, "w");
    let Some(SettingValue::Code(on_run)) = w.get("on_run") else {
        panic!("on_run is a code slot: {w:?}");
    };
    assert_eq!(
        on_run.slot_params,
        [Some("run".to_owned()), Some("changes".to_owned())]
    );
    assert_eq!(on_run.params, Vec::<Param>::new());
    let StmtKind::For(each) = &on_run.body.stmts[0].kind else {
        panic!("a for: {:?}", on_run.body.stmts);
    };
    assert_eq!(each.iter, Iter::Expr(Expr::Local("changes".into())));
    assert_eq!(
        each.body.stmts[0].kind,
        StmtKind::Shell(ShellLine {
            parts: vec![
                ShellPart::Text("echo ".into()),
                ShellPart::Interp {
                    value: field("run", "id"),
                    quote: Quote::Bare,
                },
                ShellPart::Text(" ".into()),
                ShellPart::Interp {
                    value: Expr::Local("c".into()),
                    quote: Quote::Bare,
                },
                ShellPart::Text(" → 本番".into()),
            ]
        })
    );
    assert!(matches!(
        w.get("on_stop"),
        Some(SettingValue::Code(Code { slot_params, .. })) if slot_params.is_empty()
    ));
    let jail = &program.sandboxes[0].settings;
    assert_eq!(
        jail.get("read_write"),
        Some(&SettingValue::Value(Value::List(vec![
            text("/srv/ünïcödé/runs"),
            text("/tmp/日本"),
        ])))
    );
    assert_eq!(
        jail.get("read_only"),
        Some(&SettingValue::Value(Value::List(Vec::new())))
    );
}

#[test]
fn a_slot_naming_a_proc_holds_the_procs_code() {
    let program = ir_of(
        r#"import "afkd"; import "svc:manual"

ship :: service(manual) {
  work_dir "/srv/アプリ"
  on_start warm
  on_run   build
  on_stop  proc() {
    t := STAGING
    $ echo #{t.host}
  }
}

/// Builds the release, declared after the service that names it.
///
/// Parameters:
///   r : The run it builds for.
build :: proc(r: afkd.Run) {
  for step in [ "build", "test — 試験" ] {
    $ cargo #{step} --offline #{r.id}
  }
}

warm :: proc() {
  $ echo "予熱 ✓"
}

Target :: struct {
  host: str,
  pick: proc(xs: list[str]) -> str,
}

STAGING :: Target {
  host "staging.example.com"
  pick first_host
}

first_host :: proc(hosts: list[str]) -> str {
  hosts[0] ?? ""
}
"#,
        &[],
    );
    let ship = service(&program, "ship");
    let proc_code = |identity: &str| {
        let found = program.procs.iter().find(|p| p.origin.identity == identity);
        &found.unwrap_or_else(|| panic!("no proc {identity}")).code
    };
    let Some(SettingValue::Code(on_run)) = ship.get("on_run") else {
        panic!("on_run is a code slot: {ship:?}");
    };
    let build = proc_code("build");
    // The proc's parameters are the slot's, passed by the kind; its body is the slot's.
    assert_eq!(on_run.slot_params, [Some("r".to_owned())]);
    assert_eq!(on_run.params, Vec::<Param>::new());
    assert!(on_run.passed_run);
    assert_eq!(on_run.body, build.body);
    assert_eq!((&on_run.file, on_run.line), (&build.file, build.line));
    // A slot is named by its key, the proc it names by its own name.
    assert_eq!(on_run.name, "on_run");
    assert_eq!(build.name, "build");
    assert_eq!(on_run.body.stmts.len(), 1, "{on_run:?}");
    let Some(SettingValue::Code(on_start)) = ship.get("on_start") else {
        panic!("on_start is a code slot: {ship:?}");
    };
    assert_eq!(on_start.slot_params, Vec::<Option<String>>::new());
    assert!(!on_start.passed_run);
    assert_eq!(on_start.body, proc_code("warm").body);
    // A struct constant's proc field written as a proc's name is that proc.
    let stop = slot(ship, "on_stop");
    let StmtKind::Let {
        value: Expr::Value(Value::Struct { fields, .. }),
        ..
    } = &stop[0].kind
    else {
        panic!("a copy of the struct constant: {stop:?}");
    };
    assert_eq!(
        fields.get("pick"),
        Some(&Value::Proc(ProcRef::Named("first_host".into())))
    );
    assert!(!program
        .procs
        .iter()
        .any(|p| p.origin.identity == "STAGING::pick"));
}

#[test]
fn code_is_named_by_its_slot_key_its_proc_or_main() {
    let program = ir_of(
        r#"import "afkd"; import "svc:manual"

w :: service(manual) {
  work_dir "/srv/アプリ"
  on_run proc(run: afkd.Run) {
    $ echo 日本
  }
}

main :: proc() {
  tidy()
}

tidy :: proc() {
  inner :: proc() {
    $ true
  }
  inner()
}
"#,
        &[],
    );
    let Some(SettingValue::Code(on_run)) = service(&program, "w").get("on_run") else {
        panic!("on_run is a code slot");
    };
    assert_eq!(on_run.name, "on_run");
    let names: Vec<_> = program
        .procs
        .iter()
        .map(|p| (p.origin.identity.as_str(), p.code.name.as_str()))
        .collect();
    let main = ("main~daemon", "main~daemon");
    assert!(names.contains(&main), "{names:?}");
    assert!(names.contains(&("tidy", "tidy")), "{names:?}");
    let local = names
        .iter()
        .find(|(identity, _)| identity.ends_with("inner"));
    let (identity, name) = local.unwrap_or_else(|| panic!("a local proc: {names:?}"));
    assert_eq!(identity, name, "{names:?}");
    assert_eq!(afkd_lang::written_name(name), "inner");
}

#[test]
fn a_proc_written_inline_in_a_files_main_is_labelled_by_main() {
    // The run tree labels a call by `written_name` of the code's name, so the hidden `main~`
    // name of the file's `main` never shows, though the proc is held by it.
    let program = ir_of(
        "main :: proc() {\n  base := 2\n  twice := proc(n: int) -> int { n * base }\n  _ = twice(3)\n}\n",
        &[],
    );
    let names: Vec<_> = program
        .procs
        .iter()
        .map(|p| p.code.name.as_str())
        .filter(|name| afkd_lang::is_inline_proc(name))
        .collect();
    assert_eq!(names, ["main~daemon::proc@3"]);
    assert_eq!(afkd_lang::written_name(names[0]), "main::proc@3");
}

#[test]
fn a_program_with_an_error_builds_nothing() {
    let errors = errors_of(
        r#"

t :: proc() {
  _n := 1 + "two"
}
"#,
    );
    assert_eq!(
        errors.lines().next(),
        Some("daemon.afk:4:9: error: + takes no strings"),
        "{errors}"
    );
}

#[test]
fn a_setting_that_cannot_be_evaluated_is_an_error() {
    let errors = errors_of(
        r#"import "afkd"; import "std:env"; import "svc:manual"; import "ai:claude"

big :: queue { capacity 9223372036854775807 + 1 }

b :: agent(claude) {
  timeout 2562047788015h + 2562047788015h
}

site :: service(manual) {
  work_dir env.get("SITE_DIR") ?? fail("SITE_DIR is unset — 日本")
  description fail("no description — 日本")
  on_run proc(run: afkd.Run) { }
}
"#,
    );
    assert_eq!(
        errors
            .lines()
            .filter(|l| l.contains(": error: "))
            .collect::<Vec<_>>(),
        [
            "daemon.afk:3:25: error: integer overflow",
            "daemon.afk:6:11: error: duration overflow",
            "daemon.afk:10:35: error: failed at load: SITE_DIR is unset — 日本",
            "daemon.afk:11:15: error: fail(\"no description — 日本\") cannot be evaluated at load",
        ],
        "{errors}"
    );
}

#[test]
fn a_setting_reads_a_set_variable_past_its_fail_fallback() {
    // A `fail(…)` on the right of `??` in a setting runs only when the left side gives no
    // value: a set variable is the setting's value, the `Ok` an `ok(…)` reads its value, and
    // an unset one fails the load at the `fail`.
    let src = r#"import "afkd"; import "std:env"; import "std:int"; import "svc:webhook"

lanes :: queue { capacity ok(int.from_str(env.get("AFKD_LANES") ?? "")) ?? fail("AFKD_LANES is no number") }

deploy :: service(webhook) {
  secret env.get("DEPLOY_HOOK_SECRET") ?? fail("DEPLOY_HOOK_SECRET is unset — 日本")
  queue  lanes
  on_run proc(run: afkd.Run, request: webhook.Request) { }
}
"#;
    let secret = "0123456789abcdef-秘密 ✓-0123456789abcdef";
    let program = ir_of(src, &[("DEPLOY_HOOK_SECRET", secret), ("AFKD_LANES", "2")]);
    assert_eq!(
        service(&program, "deploy").get("secret"),
        Some(&SettingValue::Value(text(secret)))
    );
    let lanes = program
        .queues
        .iter()
        .find(|q| q.origin.identity == "lanes")
        .expect("the lanes queue");
    assert_eq!(
        lanes.settings.get("capacity"),
        Some(&SettingValue::Value(Value::Int(2)))
    );
    let dir = config_dir(&[("daemon.afk", src)]);
    let errors = build_ir(dir.path(), &[], &[("AFKD_LANES", "2")])
        .expect_err("an unset secret fails the load");
    assert_eq!(
        errors
            .lines()
            .filter(|l| l.contains(": error: "))
            .collect::<Vec<_>>(),
        ["daemon.afk:6:43: error: failed at load: DEPLOY_HOOK_SECRET is unset — 日本"],
        "{errors}"
    );
}

#[test]
fn a_struct_is_a_value_at_load_and_a_map_in_code() {
    let program = ir_of(
        r#"import "afkd"; import "svc:manual"

Repo :: struct { path: str, branch: str }

AFKD_REPO :: Repo{ path: "/srv/日本/afkd", branch: "main" }

site :: service(manual) {
  work_dir AFKD_REPO.path
  on_run proc(run: afkd.Run) {
    r := Repo{ path: AFKD_REPO.path, branch: "next" }
    $ echo #{r.branch}
  }
}
"#,
        &[],
    );
    let settings = service(&program, "site");
    assert_eq!(
        settings.get("work_dir"),
        Some(&SettingValue::Value(text("/srv/日本/afkd")))
    );
    // A constant's field is a literal key path, read at load (§5.7).
    assert_eq!(
        slot(settings, "on_run")[0].kind,
        StmtKind::Let {
            name: "r".into(),
            value: Expr::Map(vec![
                ("path".into(), Expr::Value(text("/srv/日本/afkd"))),
                ("branch".into(), Expr::Value(text("next"))),
            ]),
        }
    );
}

/// The IR of a tree whose `daemon.afk` is `src`, `@test/tracker` installed, under the
/// environment `vars`.
#[track_caller]
fn tracker_ir_of(src: &str, vars: &[(&str, &str)]) -> Program {
    let dir = config_dir(&[("daemon.afk", src)]);
    let installed = [provider(dir.path(), "@test/tracker")];
    match build_ir(dir.path(), &installed, vars) {
        Ok(program) => program,
        Err(errors) => panic!("expected a clean build, got:\n{errors}"),
    }
}

#[test]
fn a_plugin_struct_holds_every_field_at_load_and_in_code() {
    // A plugin's struct is filled from its manifest's defaults (§16.3): a constant's value at
    // load holds every field, and a literal in code builds a map of every field, those written
    // in the order written, then each one it leaves out, the secret one's value marked to be
    // masked. A plugin enum's member is its name, folded at load.
    let program = tracker_ir_of(
        r#"import "afkd"; import "std:env"; import "svc:manual"
import "@test/tracker"

WS :: tracker.Workspace{ api_key: env.get("TRACKER_KEY") ?? "" }

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    ws := tracker.Workspace{ api_key: "lin_api_#{run.id}", watch: [ tracker.Priority.High ] }
    $ echo #{WS.base_url} #{ws.base_url}
  }
}
"#,
        &[("TRACKER_KEY", "lin_api_秘密 0123456789")],
    );
    let on_run = slot(service(&program, "site"), "on_run");
    assert_eq!(
        on_run[0].kind,
        StmtKind::Let {
            name: "ws".into(),
            value: Expr::Map(vec![
                (
                    "api_key".into(),
                    Expr::Secret(Box::new(Expr::Str(vec![
                        Part::Text("lin_api_".into()),
                        Part::Interp(field("run", "id")),
                    ]))),
                ),
                ("watch".into(), Expr::List(vec![Expr::Value(text("High"))])),
                (
                    "base_url".into(),
                    Expr::Value(text("https://tracker.example.com"))
                ),
                ("team".into(), Expr::Value(Value::Nil)),
            ]),
        }
    );
    // The constant's field is read at load, its default filled.
    let StmtKind::Shell(line) = &on_run[1].kind else {
        panic!("a $ line: {:?}", on_run[1].kind);
    };
    assert_eq!(
        line.parts[1],
        ShellPart::Interp {
            value: Expr::Value(text("https://tracker.example.com")),
            quote: Quote::Bare,
        }
    );
    // Its secret, read at load, is one every run masks.
    let secrets: Vec<&str> = program.secrets.iter().collect();
    assert_eq!(secrets, ["lin_api_秘密 0123456789"]);
}

#[test]
fn an_assignment_to_a_secret_field_is_marked_to_mask_what_it_stores() {
    // Each place that ends in a plugin struct's `secret` field marks its statement (§16.3):
    // `=` of a plain value and of one read from the field, a nested place and a
    // destructuring's target; a field that is not secret and
    // a plain local are not marked.
    let program = tracker_ir_of(
        r##"import "afkd"; import "std:int"; import "svc:manual"
import "@test/tracker"

pair :: proc() -> str, int {
  return "tok-fourth", 1
}

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    mut ws := tracker.Workspace{ api_key: "tok-first" }
    ws.api_key = "tok-second-秘密"
    ws.api_key = "#{ws.api_key}-tail"
    mut wss: list[tracker.Workspace] = [ ws ]
    wss[0].api_key = "tok-third"
    mut n := 0
    ws.api_key, n = pair()
    ws.base_url = "https://eu.tracker.example.com"
    mut plain := "tok-fifth"
    plain = "tok-sixth"
    $ echo #{ws.api_key} #{int.to_str(n)} #{plain} #{int.to_str(len(wss))}
  }
}
"##,
        &[],
    );
    let marked: Vec<Vec<bool>> = slot(service(&program, "site"), "on_run")
        .iter()
        .filter_map(|stmt| match &stmt.kind {
            StmtKind::Assign { secret, .. } => Some(vec![*secret]),
            StmtKind::AssignMany { secret, .. } => Some(secret.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        marked,
        [
            vec![true],
            vec![true],
            vec![true],
            vec![true, false],
            vec![false],
            vec![false],
        ]
    );
}

#[test]
fn a_destructuring_and_a_discard_lower_with_none_for_each_underscore() {
    let program = ir_of(
        r#"import "afkd"; import "svc:manual"

split :: proc(s: str) -> str, str {
  return s, "日本 x"
}

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    head, _ := split("a b")
    mut m := { k: "" }
    _, m["k"] = split(head)
    _ = sh("cargo fmt --check")
    $ echo #{head} #{m["k"] ?? ""}
  }
}
"#,
        &[],
    );
    assert_eq!(
        program.procs[0].code.body.stmts[0].kind,
        StmtKind::Return(vec![Expr::Local("s".into()), Expr::Value(text("日本 x"))])
    );
    let split = |arg_value: Expr| Expr::Call {
        callee: Callee::Proc("split".into()),
        args: vec![arg(arg_value)],
    };
    let body = slot(service(&program, "site"), "on_run");
    assert_eq!(
        body[0].kind,
        StmtKind::LetMany {
            names: vec![Some("head".into()), None],
            value: split(Expr::Value(text("a b"))),
        }
    );
    assert_eq!(
        body[2].kind,
        StmtKind::AssignMany {
            targets: vec![
                None,
                Some(Expr::Index {
                    base: Box::new(Expr::Local("m".into())),
                    index: Box::new(Expr::Value(text("k"))),
                }),
            ],
            value: split(Expr::Local("head".into())),
            secret: vec![false, false],
        }
    );
    assert_eq!(
        body[3].kind,
        StmtKind::Discard(Expr::Call {
            callee: Callee::Std {
                ns: None,
                name: "sh",
            },
            args: vec![arg(Expr::Value(text("cargo fmt --check")))],
        })
    );
}

#[test]
fn a_parallel_value_lowers_with_each_branch_ending_on_the_value_it_gives() {
    let program = ir_of(
        r##"import "afkd"; import "std:int"; import "svc:manual"

label :: proc(s: str) -> str {
  "#{s} ✓"
}

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    web, api := parallel {
      label("web")
      {
        $ make
        label("日本")
      }
    }
    names := parallel(max=2) for s in [ "a", "b" ] { label(s) }
    parallel {
      $ echo #{web}
    }
    $ echo #{api} #{int.to_str(len(names))}
  }
}
"##,
        &[],
    );
    let body = slot(service(&program, "site"), "on_run");
    let StmtKind::LetMany { names, value } = &body[0].kind else {
        panic!("a destructuring: {:?}", body[0].kind);
    };
    assert_eq!(names, &[Some("web".to_owned()), Some("api".to_owned())]);
    let Expr::Parallel {
        max: None,
        body: branches,
    } = value
    else {
        panic!("a parallel value: {value:?}");
    };
    let ParallelBody::Block(block) = &**branches else {
        panic!("branches: {branches:?}");
    };
    let [first, second] = block.stmts.as_slice() else {
        panic!("two branches: {:?}", block.stmts);
    };
    assert!(
        matches!(first.kind, StmtKind::Expr(Expr::Call { .. })),
        "{first:?}"
    );
    let StmtKind::Block(inner) = &second.kind else {
        panic!("a bare block: {:?}", second.kind);
    };
    assert!(matches!(inner.stmts[0].kind, StmtKind::Shell(_)));
    assert!(matches!(
        inner.stmts[1].kind,
        StmtKind::Expr(Expr::Call { .. })
    ));
    let StmtKind::Let { value, .. } = &body[1].kind else {
        panic!("a local: {:?}", body[1].kind);
    };
    let Expr::Parallel {
        max: Some(max),
        body: branches,
    } = value
    else {
        panic!("a parallel value: {value:?}");
    };
    assert_eq!(**max, Expr::Value(Value::Int(2)));
    let ParallelBody::For(each) = &**branches else {
        panic!("a loop: {branches:?}");
    };
    assert!(matches!(
        each.body.stmts[0].kind,
        StmtKind::Expr(Expr::Call { .. })
    ));
    // One that starts a line stays a statement, its branches lowered as statements.
    let StmtKind::Parallel {
        max: None,
        body: ParallelBody::Block(block),
    } = &body[2].kind
    else {
        panic!("a statement: {:?}", body[2].kind);
    };
    assert!(matches!(block.stmts[0].kind, StmtKind::Shell(_)));
}

#[test]
fn compound_durations_build_in_settings_calls_and_jitter() {
    // Wherever a duration goes, a compound builds to the milliseconds its parts add up to.
    let program = ir_of(
        r#"import "afkd"; import "svc:interval"; import "ai:claude"

brownout :: service(interval) {
  every 4m30s~7m
  on_run proc(run: afkd.Run) {
    _ = sh("make", timeout=1m30s)
  }
}

b :: agent(claude) {
  timeout 1h30m
}
"#,
        &[],
    );
    let brownout = service(&program, "brownout");
    assert_eq!(
        brownout.get("every"),
        Some(&SettingValue::Jitter(
            Value::Duration(270_000),
            Value::Duration(420_000)
        ))
    );
    assert_eq!(
        program.agents[0].settings.get("timeout"),
        Some(&SettingValue::Value(Value::Duration(5_400_000)))
    );
    assert_eq!(
        slot(brownout, "on_run")[0].kind,
        StmtKind::Discard(Expr::Call {
            callee: Callee::Std {
                ns: None,
                name: "sh",
            },
            args: vec![
                arg(Expr::Value(text("make"))),
                Arg {
                    name: Some("timeout".into()),
                    mutable: false,
                    value: Expr::Value(Value::Duration(90_000)),
                },
            ],
        })
    );
}

#[test]
fn a_missing_literal_key_of_a_constant_fails_the_build() {
    // A literal key path off a constant is a `V?` to the checker, so each read here takes
    // `??`, with or without parentheses, and the builder still checks its keys at load, in
    // code too, in the constant evaluator's words: the fallback does not stand in for a key
    // the constant does not have.
    let errors = errors_of(
        r#"import "std:int"

SITES :: { blog: "/srv/日本 blog", "web-ui": "/srv/ui" }

Checkout :: struct { ports: map[str, int] }

REPO :: Checkout{ ports: { web: 8080 } }

need :: proc(s: str) {
  $ echo #{s}
}

port :: proc(n: int) {
  $ echo #{int.to_str(n)}
}

go :: proc() {
  need(SITES["shop"] ?? "")
  need(SITES["shop 日本"] ?? "")
  need(SITES["web-uj"] ?? "")
  need((SITES)["shop"] ?? "")
  port(REPO.ports["webb"] ?? 0)
  need(SITES[("web-uj")] ?? "")
  need(((SITES))["shop 日本"] ?? "")
}
"#,
    );
    assert_eq!(
        errors,
        r#"daemon.afk:18:14: error: constant map SITES has no key "shop"
  need(SITES["shop"] ?? "")
             ^^^^^^
  hint: its keys are blog, web-ui
daemon.afk:19:14: error: constant map SITES has no key "shop 日本"
  need(SITES["shop 日本"] ?? "")
             ^^^^^^^^^^^
  hint: its keys are blog, web-ui
daemon.afk:20:14: error: constant map SITES has no key "web-uj"
  need(SITES["web-uj"] ?? "")
             ^^^^^^^^
  hint: did you mean "web-ui"?
daemon.afk:21:16: error: constant map SITES has no key "shop"
  need((SITES)["shop"] ?? "")
               ^^^^^^
  hint: its keys are blog, web-ui
daemon.afk:22:19: error: constant map REPO.ports has no key "webb"
  port(REPO.ports["webb"] ?? 0)
                  ^^^^^^
  hint: did you mean "web"?
daemon.afk:23:15: error: constant map SITES has no key "web-uj"
  need(SITES[("web-uj")] ?? "")
              ^^^^^^^^
  hint: did you mean "web-ui"?
daemon.afk:24:18: error: constant map SITES has no key "shop 日本"
  need(((SITES))["shop 日本"] ?? "")
                 ^^^^^^^^^^^
  hint: its keys are blog, web-ui
"#
    );
}

#[test]
fn a_constant_read_folds_and_a_run_time_read_does_not() {
    // Every map read is a `V?` to the checker (the case
    // `conformance/types/every_map_read_is_optional_off_a_constant_too.afk`), and the builder
    // folds a literal key path off a constant whatever its parentheses, so the left side of
    // its `??` is the key's value. A read off a local, with a computed key or off a map
    // literal stays a read for the run, `nil` when missing.
    let program = ir_of(
        r#"import "afkd"; import "svc:manual"

SITES :: { blog: "/srv/日本 blog", "web-ui": "/srv/ui" }

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    name := "shop"
    s := SITES
    a := SITES["blog"] ?? ""
    b := SITES["web-ui"] ?? ""
    c := s["shop"] ?? "x"
    d := SITES[name] ?? "y"
    e := { a: "1" }["b"] ?? "z"
    f := (SITES)["blog"] ?? ""
    g := ((SITES))["web-ui"] ?? ""
    h := SITES[("web-ui")] ?? ""
    $ echo #{a} #{b} #{c} #{d} #{e} #{f} #{g} #{h}
  }
}
"#,
        &[],
    );
    let body = slot(service(&program, "site"), "on_run");
    let lhs = |i: usize| match &body[i].kind {
        StmtKind::Let {
            value:
                Expr::Binary {
                    op: BinaryOp::Coalesce,
                    lhs,
                    ..
                },
            ..
        } => (**lhs).clone(),
        other => panic!("statement {i} is a ??: {other:?}"),
    };
    for i in [2, 7] {
        assert_eq!(lhs(i), Expr::Value(text("/srv/日本 blog")), "statement {i}");
    }
    for i in [3, 8, 9] {
        assert_eq!(lhs(i), Expr::Value(text("/srv/ui")), "statement {i}");
    }
    for i in 4..=6 {
        assert!(
            matches!(lhs(i), Expr::Field { .. } | Expr::Index { .. }),
            "statement {i} reads at run time: {:?}",
            lhs(i)
        );
    }
}

#[test]
fn a_parenthesized_package_constant_read_folds() {
    // A constant qualified through its package is a constant base too, parenthesized or
    // not: the read folds, and a missing key is the same load error either way, `??` or not.
    const SITES: (&str, &str) = (
        "apps/sites.afk",
        "\nSITES :: { blog: \"/srv/日本 blog\", \"web-ui\": \"/srv/ui\" }\n",
    );
    let dir = config_dir(&[
        (
            "daemon.afk",
            r#"import "afkd"; import "svc:manual"; import "apps"

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    a := apps.SITES["blog"] ?? ""
    b := (apps.SITES)["blog"] ?? ""
    $ echo #{a} #{b}
  }
}
"#,
        ),
        SITES,
    ]);
    let program = match build_ir(dir.path(), &[], &[]) {
        Ok(program) => program,
        Err(errors) => panic!("expected a clean build, got:\n{errors}"),
    };
    let body = slot(service(&program, "site"), "on_run");
    for (i, stmt) in body[..2].iter().enumerate() {
        let StmtKind::Let {
            value:
                Expr::Binary {
                    op: BinaryOp::Coalesce,
                    lhs,
                    ..
                },
            ..
        } = &stmt.kind
        else {
            panic!("statement {i} is a ??: {:?}", stmt.kind);
        };
        assert_eq!(**lhs, Expr::Value(text("/srv/日本 blog")), "statement {i}");
    }

    let dir = config_dir(&[
        (
            "daemon.afk",
            r#"
import "apps"

need :: proc(s: str) {
  $ echo #{s}
}

go :: proc() {
  need(apps.SITES["shop"] ?? "")
  need((apps.SITES)["shop"] ?? "")
}
"#,
        ),
        SITES,
    ]);
    assert_eq!(
        build_ir(dir.path(), &[], &[]).unwrap_err(),
        r#"daemon.afk:9:19: error: constant map apps.SITES has no key "shop"
  need(apps.SITES["shop"] ?? "")
                  ^^^^^^
  hint: its keys are blog, web-ui
daemon.afk:10:21: error: constant map apps.SITES has no key "shop"
  need((apps.SITES)["shop"] ?? "")
                    ^^^^^^
  hint: its keys are blog, web-ui
"#
    );
}

#[test]
fn a_dollar_value_lowers_to_a_shell_expression() {
    let program = ir_of(
        r#"import "afkd"; import "svc:manual"

tests :: proc() -> result[afkd.Process_Result, afkd.Process_Error] {
  return $ cargo test \
    --workspace
}

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    x := "日本 a;b"
    mut _r := $ echo #{x} → 本番 // the shell's
    _ = $ false
    _r = tests()
    $ echo "a #{x}" '日本 #{x}'
  }
}
"#,
        &[],
    );
    assert_eq!(
        program.procs[0].code.body.stmts[0].kind,
        StmtKind::Return(vec![Expr::Shell(ShellLine {
            parts: vec![ShellPart::Text("cargo test \\\n    --workspace".into())]
        })])
    );
    let body = slot(service(&program, "site"), "on_run");
    assert_eq!(
        body[1].kind,
        StmtKind::Let {
            name: "_r".into(),
            value: Expr::Shell(ShellLine {
                parts: vec![
                    ShellPart::Text("echo ".into()),
                    ShellPart::Interp {
                        value: Expr::Local("x".into()),
                        quote: Quote::Bare,
                    },
                    ShellPart::Text(" → 本番 // the shell's".into()),
                ]
            }),
        }
    );
    assert_eq!(
        body[2].kind,
        StmtKind::Discard(Expr::Shell(ShellLine {
            parts: vec![ShellPart::Text("false".into())]
        }))
    );
    // A `#{…}` inside quotes of the author's own carries that quote.
    let x = |quote| ShellPart::Interp {
        value: Expr::Local("x".into()),
        quote,
    };
    assert_eq!(
        body[4].kind,
        StmtKind::Shell(ShellLine {
            parts: vec![
                ShellPart::Text("echo \"a ".into()),
                x(Quote::Double),
                ShellPart::Text("\" '日本 ".into()),
                x(Quote::Single),
                ShellPart::Text("'".into()),
            ]
        })
    );
}

#[test]
fn a_fail_in_an_expression_lowers_to_a_fail_expression() {
    // Inside an expression `fail(…)` is its own form (reference §4.9); on a line of its
    // own, parenthesized or not, it stays the statement.
    let program = ir_of(
        r#"import "afkd"; import "svc:manual"

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    m := { "web-ui": "日本 ✓" }
    x := m["web-ui"] ?? fail("missing — 決して")
    (fail())
    $ echo #{x}
  }
}
"#,
        &[],
    );
    let body = slot(service(&program, "site"), "on_run");
    assert_eq!(
        body[1].kind,
        StmtKind::Let {
            name: "x".into(),
            value: Expr::Binary {
                op: BinaryOp::Coalesce,
                lhs: Box::new(Expr::Index {
                    base: Box::new(Expr::Local("m".into())),
                    index: Box::new(Expr::Value(text("web-ui"))),
                }),
                rhs: Box::new(Expr::Fail(Some(Box::new(Expr::Value(text(
                    "missing — 決して"
                )))))),
            },
        }
    );
    assert_eq!(body[2].kind, StmtKind::Fail(None));
}

#[test]
fn bare_and_bracketed_settings_lists_build_the_same() {
    // Two spellings of one service: every list setting is one value, the
    // bare `ignore` wrapped over two lines included. Only the code slot's line moves.
    let settings = |src: &str| -> Vec<(String, SettingValue)> {
        let program = ir_of(src, &[]);
        service(&program, "rebuild_docs")
            .entries
            .iter()
            .filter(|s| !matches!(s.value, SettingValue::Code(_)))
            .map(|s| (s.key.clone(), s.value.clone()))
            .collect()
    };
    let bracketed = settings(support::BRACKETED_LISTS);
    assert_eq!(settings(support::BARE_LISTS), bracketed);
    let get = |key: &str| bracketed.iter().find(|(k, _)| k == key).map(|(_, v)| v);
    let strings =
        |items: &[&str]| SettingValue::Value(Value::List(items.iter().map(|i| text(i)).collect()));
    assert_eq!(get("paths"), Some(&strings(&["docs", "README.md"])));
    assert_eq!(
        get("events"),
        Some(&SettingValue::List(vec![
            SettingValue::Word("Create".into()),
            SettingValue::Word("Modify".into()),
        ]))
    );
    assert_eq!(get("match"), Some(&strings(&["**/*.md"])));
    assert_eq!(
        get("ignore"),
        Some(&strings(&["**/node_modules/**", "*.tmp"]))
    );
}

#[test]
fn a_lone_value_of_a_list_key_is_a_list_of_one_and_a_list_stays_one() {
    let program = ir_of(
        r#"import "afkd"; import "svc:fswatch"; import "svc:monthly"

DOC_PATHS :: [ "docs", "日本/設計 ノート" ]

work_jail :: jail {
  read_write "/srv/リポ"
  read_only  run.scratch_dir
}

docs :: service(fswatch) {
  paths  DOC_PATHS
  events Modify
  match  "**/*.md"
  jail work_jail
  on_run proc(run: afkd.Run, changes: list[str]) {
    $ make docs
  }
}

mid :: service(monthly) {
  day 15
  at  "02:00"
  on_run proc(run: afkd.Run) {
    $ make
  }
}

end :: service(monthly) {
  day Last, 1
  at  "23:30", "06:00"
  on_run proc(run: afkd.Run) {
    $ make
  }
}
"#,
        &[],
    );
    let docs = service(&program, "docs");
    // A constant list is that list, not a list holding it.
    assert_eq!(
        docs.get("paths"),
        Some(&SettingValue::Value(Value::List(vec![
            text("docs"),
            text("日本/設計 ノート"),
        ])))
    );
    assert_eq!(
        docs.get("events"),
        Some(&SettingValue::List(vec![SettingValue::Word(
            "Modify".into()
        )]))
    );
    assert_eq!(
        docs.get("match"),
        Some(&SettingValue::Value(Value::List(vec![text("**/*.md")])))
    );
    // A list of words or values shapes a lone value as it shapes each written item.
    let mid = service(&program, "mid");
    assert_eq!(
        mid.get("day"),
        Some(&SettingValue::List(vec![SettingValue::Value(Value::Int(
            15
        ))]))
    );
    assert_eq!(
        mid.get("at"),
        Some(&SettingValue::Value(Value::List(vec![text("02:00")])))
    );
    let end = service(&program, "end");
    assert_eq!(
        end.get("day"),
        Some(&SettingValue::List(vec![
            SettingValue::Word("Last".into()),
            SettingValue::Value(Value::Int(1)),
        ]))
    );
    assert_eq!(
        end.get("at"),
        Some(&SettingValue::Value(Value::List(vec![
            text("23:30"),
            text("06:00"),
        ])))
    );
    // A lone path is a list of one, and a lone listed scratch dir binds nothing more.
    let jail = &program.sandboxes[0].settings;
    assert_eq!(
        jail.get("read_write"),
        Some(&SettingValue::Value(Value::List(vec![text("/srv/リポ")])))
    );
    assert_eq!(
        jail.get("read_only"),
        Some(&SettingValue::Value(Value::List(Vec::new())))
    );
}

#[test]
fn a_settings_file_reads_bare_and_lone_lists_as_its_bracketed_ones() {
    // The companion's file goes through the settings-file reader, not the IR builder: a
    // lone string, a bare list of words and a wrapped list come back as their bracketed
    // spellings do.
    let read = |file: &str| {
        let dir = config_dir(&[("daemon.afk", "\n"), ("plugins/@examples/web_ui.afk", file)]);
        let installed = [companion(dir.path(), "@examples/web_ui")];
        let program = build_ir(dir.path(), &installed, &[("WEB_UI_TOKEN", "監視")])
            .unwrap_or_else(|errors| panic!("expected a clean build, got:\n{errors}"));
        program.companions[0].settings.clone()
    };
    let bare = read(
        "token   env.get(\"WEB_UI_TOKEN\") ?? \"\"\norigins \"https://例え.jp\"\npanels  Board,\n        Log\n",
    );
    let bracketed =
        read("token   env.get(\"WEB_UI_TOKEN\") ?? \"\"\norigins [ \"https://例え.jp\" ]\npanels  [ Board, Log ]\n");
    assert_eq!(bare.get("origins"), bracketed.get("origins"));
    assert_eq!(bare.get("panels"), bracketed.get("panels"));
    assert_eq!(
        bare.get("origins"),
        Some(&SettingValue::Value(Value::List(vec![text(
            "https://例え.jp"
        )])))
    );
    assert_eq!(
        bare.get("panels"),
        Some(&SettingValue::List(vec![
            SettingValue::Word("Board".into()),
            SettingValue::Word("Log".into()),
        ]))
    );
    assert_eq!(
        read("token env.get(\"WEB_UI_TOKEN\") ?? \"\"\npanels Runs\n").get("panels"),
        Some(&SettingValue::List(vec![SettingValue::Word("Runs".into())]))
    );
}

#[test]
fn a_settings_file_reads_a_bare_word_as_a_word() {
    // A companion's word key, a list of words and a lone word, each written bare, read as
    // words (§5.2, §16.4), and a bare list or lone word as the bracketed list.
    let read = |file: &str| {
        let dir = config_dir(&[("daemon.afk", "\n"), ("plugins/@examples/web_ui.afk", file)]);
        let installed = [companion(dir.path(), "@examples/web_ui")];
        let program = build_ir(dir.path(), &installed, &[("WEB_UI_TOKEN", "監視 — 日本")])
            .unwrap_or_else(|errors| panic!("expected a clean build, got:\n{errors}"));
        program.companions[0].settings.clone()
    };
    let token = "token  env.get(\"WEB_UI_TOKEN\") ?? \"\"\n";
    for (bare, bracketed) in [
        (
            "theme  Dark\npanels Board, Runs\n",
            "theme  Dark\npanels [ Board, Runs ]\n",
        ),
        (
            "theme  Light\npanels Log\n",
            "theme  Light\npanels [ Log ]\n",
        ),
    ] {
        assert_eq!(
            read(&format!("{token}{bracketed}")),
            read(&format!("{token}{bare}")),
            "{bracketed}"
        );
    }
    let words = read(&format!("{token}theme  Dark\npanels [ Board, Runs ]\n"));
    assert_eq!(words.get("theme"), Some(&SettingValue::Word("Dark".into())));
    assert_eq!(
        words.get("panels"),
        Some(&SettingValue::List(vec![
            SettingValue::Word("Board".into()),
            SettingValue::Word("Runs".into()),
        ]))
    );
    assert_eq!(
        read(&format!("{token}panels Log\n")).get("panels"),
        Some(&SettingValue::List(vec![SettingValue::Word("Log".into())]))
    );
}

#[test]
fn a_provider_config_file_reads_each_bare_word_as_a_word() {
    // The conformance case's provider `@local/opt` takes its enum's members in an optional
    // key, an `enum?`, an optional list and a map (§5.2, §16.4). A word reads as a word, a
    // list of them as a list of words, bare or in brackets, and a map's entry as the member's
    // name.
    const CASE: &str = "tests/conformance/config_files/a_provider_config_file_takes_each_word_bare";
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(CASE);
    let read = |path: &str| {
        fs::read_to_string(root.join(path)).unwrap_or_else(|err| panic!("{path}: {err}"))
    };
    let opt = StandIn {
        install: "@local/opt".into(),
        shape: PluginShape::Provider,
        manifest: read("plugins/@local/opt/afkd-plugin.toml"),
        skills: Vec::new(),
    };
    let plugins = Plugins::new(&[opt], support::agents()).unwrap_or_else(|err| panic!("{err}"));
    let daemon = read("daemon.afk");
    let settings = |file: &str| {
        let files = [
            (ENTRY_FILE.into(), daemon.clone()),
            ("plugins/@local/opt.afk".into(), file.to_owned()),
        ];
        let (found, program) = build_tree(&files, &plugins, &|_| None, None);
        let Some(program) = program else {
            panic!("{file}: expected a clean build, got:\n{found:#?}");
        };
        program.provider_configs[0].settings.clone()
    };
    for (bare, bracketed) in [
        ("level High\n", "level [ High ]\n"),
        ("level High, Low\n", "level [ High, Low ]\n"),
    ] {
        assert_eq!(settings(bracketed), settings(bare), "{bracketed}");
    }
    let word = |w: &str| SettingValue::Word(w.into());
    let file = settings(
        "floor   High\nmode    Fast\nlevel   [ High, Low ]\nweights { web: Urgent, \"docs — 日本\": Low }\n",
    );
    assert_eq!(file.get("floor"), Some(&word("High")));
    assert_eq!(file.get("mode"), Some(&word("Fast")));
    assert_eq!(
        file.get("level"),
        Some(&SettingValue::List(vec![word("High"), word("Low")]))
    );
    let weights = Entries::from([
        ("web".to_owned(), text("Urgent")),
        ("docs — 日本".to_owned(), text("Low")),
    ]);
    assert_eq!(
        file.get("weights"),
        Some(&SettingValue::Value(Value::Map(weights)))
    );
    // A lone member of the optional list is the list of it.
    assert_eq!(
        settings("level High\n").get("level"),
        Some(&SettingValue::List(vec![word("High")]))
    );
}

#[test]
fn a_plugin_kinds_setting_builds_each_bare_word_as_a_word() {
    // The conformance case's trigger kind `probe.check` takes its enum's members in an
    // optional key, an `enum?`, an optional list and a map (§5.2, §16.3). Each line written
    // with bare words builds a word as a word, a list of them, lone or not, bare or in
    // brackets, as a list of words, and a map's entry as the member's name.
    const CASE: &str = "tests/conformance/services/a_plugin_kinds_setting_takes_its_words_bare";
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(CASE)
        .join("plugins/@local/probe/afkd-plugin.toml");
    let probe = StandIn {
        install: "@local/probe".into(),
        shape: PluginShape::Provider,
        manifest: fs::read_to_string(&manifest)
            .unwrap_or_else(|err| panic!("{}: {err}", manifest.display())),
        skills: Vec::new(),
    };
    let plugins = Plugins::new(&[probe], support::agents()).unwrap_or_else(|err| panic!("{err}"));
    let settings = |lines: &str| {
        let daemon = format!(
            "import \"afkd\"\nimport \"@local/probe\"\n\none :: service(probe) {{\n{lines}\n  on_run proc(run: afkd.Run) {{ }}\n}}\n"
        );
        let (found, program) =
            build_tree(&[(ENTRY_FILE.into(), daemon)], &plugins, &|_| None, None);
        let Some(program) = program else {
            panic!("{lines}: expected a clean build, got:\n{found:#?}");
        };
        program.services[0].settings.clone()
    };
    for (bare, bracketed) in [
        ("  level High", "  level [ High ]"),
        ("  level High, Low", "  level [ High, Low ]"),
    ] {
        assert_eq!(settings(bracketed), settings(bare), "{bare}");
    }
    let word = |w: &str| SettingValue::Word(w.into());
    let all = settings(
        "  floor   High\n  mode    Fast\n  level   High, Low\n  weights { web: Urgent, \"docs — 日本\": Low }",
    );
    assert_eq!(all.get("floor"), Some(&word("High")));
    assert_eq!(all.get("mode"), Some(&word("Fast")));
    assert_eq!(
        all.get("level"),
        Some(&SettingValue::List(vec![word("High"), word("Low")]))
    );
    let weights = Entries::from([
        ("web".to_owned(), text("Urgent")),
        ("docs — 日本".to_owned(), text("Low")),
    ]);
    assert_eq!(
        all.get("weights"),
        Some(&SettingValue::Value(Value::Map(weights)))
    );
    // A lone member of the optional list is the list of it.
    assert_eq!(
        settings("  level High").get("level"),
        Some(&SettingValue::List(vec![word("High")]))
    );
    // `nil` is an optional key's own value, an optional list's included.
    for key in ["floor", "mode", "level"] {
        assert_eq!(
            settings(&format!("  {key} nil")).get(key),
            Some(&SettingValue::Value(Value::Nil)),
            "{key} nil"
        );
    }
}

/// What every row of `a_setting_written_as_code_writes_it_builds_and_lowers_as_its_own_spelling`
/// declares above the definition it sets: a constant, a proc and a struct for each value code
/// writes in place of a setting's own spelling, and a queue named `mon`, which a bare `day Mon`
/// is never.
const SPELLED_HEADER: &str = r#"import "afkd"; import "std:env"; import "std:time"
import "svc:manual"; import "svc:fswatch"; import "svc:daily"; import "svc:hourly"; import "svc:monthly"
import "svc:interval"; import "@test/tracker"

PRIO   :: tracker.Priority.Urgent
PRIOS  :: [ tracker.Priority.Urgent, tracker.Priority.High ]
KEY    :: "lin_api_鍵 — 日本"
WS     :: tracker.Workspace{ api_key: KEY, watch: [ Urgent ] }
ENV    :: { LOG: "info — 日本" }
DESC   :: "日本 ✓"
CAP    :: 2
EVERY  :: 5m
OFF    :: false
NOBODY :: env.get("AFKD_NO_SUCH_VAR")
OPS    :: env.get("AFKD_OPS")
FRI    :: time.Weekday.Fri
DAYS   :: [ time.Weekday.Mon, FRI ]

top_priority :: proc() -> tracker.Priority {
  Urgent
}

work_days :: proc() -> list[time.Weekday] {
  DAYS
}

heavy :: queue
mon   :: queue
"#;

#[test]
fn a_setting_written_as_code_writes_it_builds_and_lowers_as_its_own_spelling() {
    // Each row sets one key of one definition, `@` in its body, in a setting's bare spelling
    // and in each other way a setting takes the same value. Every tree differs from the first
    // in that line alone, so the definition's settings and the lowered config are equal when
    // the two mean the same (§4.3, §5.2).
    let manual =
        "site :: service(manual) {\n  @\n  queue heavy\n  on_run proc(run: afkd.Run) { }\n}\n";
    let fswatch = "site :: service(fswatch) {\n  paths \"src\"\n  @\n  on_run proc(run: afkd.Run, changes: list[str]) { }\n}\n";
    let paths = "site :: service(fswatch) {\n  @\n  on_run proc(run: afkd.Run, changes: list[str]) { }\n}\n";
    let daily =
        "site :: service(daily) {\n  at \"09:00\"\n  @\n  on_run proc(run: afkd.Run) { }\n}\n";
    let hourly =
        "site :: service(hourly) {\n  at \":00\"\n  @\n  on_run proc(run: afkd.Run) { }\n}\n";
    let monthly =
        "site :: service(monthly) {\n  at \"09:00\"\n  @\n  on_run proc(run: afkd.Run) { }\n}\n";
    let interval = "site :: service(interval) {\n  @\n  on_run proc(run: afkd.Run) { }\n}\n";
    let tracker = "site :: service(tracker) {\n  team \"ENG — 開発\"\n  @\n  on_run proc(run, workspace, issue) { }\n}\n";
    let queue = "lane :: queue {\n  @\n}\nsite :: service(manual) {\n  queue lane\n  on_run proc(run: afkd.Run) { }\n}\n";
    let rows: [(&str, &str, &str, &[&str]); 21] = [
        (
            "an instances form of each machine",
            manual,
            "instances on({\"*\": n(2), \"delta-*\": n(1)})",
            &["instances on({\"*\": n(CAP), \"delta-*\": n(1)})"],
        ),
        (
            "an instances form of a count",
            manual,
            "instances n(2)",
            &["instances n(CAP)"],
        ),
        (
            "a list of afkd's words",
            fswatch,
            "events Create, Modify",
            &["events [ Create, Modify ]"],
        ),
        ("a lone word of a list", daily, "day Mon", &["day [ Mon ]"]),
        (
            "a list of time.Weekday",
            daily,
            "day Mon, Fri",
            &[
                "day [ Mon, Fri ]",
                "day time.Weekday.Mon, FRI",
                "day [ Mon, time.Weekday.Fri ]",
                "day DAYS",
                "day work_days()",
            ],
        ),
        (
            "a lone time.Weekday",
            daily,
            "day Fri",
            &["day FRI", "day time.Weekday.Fri", "day [ FRI ]"],
        ),
        (
            "an hourly list of time.Weekday",
            hourly,
            "day Mon, Fri",
            &["day DAYS", "day [ Mon, FRI ]"],
        ),
        (
            "words beside values",
            monthly,
            "day 1, First_Mon, Last",
            &["day [ 1, First_Mon, Last ]"],
        ),
        (
            "a plugin enum's member",
            tracker,
            "min_priority Urgent",
            &[
                "min_priority tracker.Priority.Urgent",
                "min_priority PRIO",
                "min_priority top_priority()",
            ],
        ),
        (
            "a list of a plugin enum",
            tracker,
            "only Urgent, High",
            &["only [ Urgent, tracker.Priority.High ]", "only PRIOS"],
        ),
        (
            "a lone member of a list",
            tracker,
            "only Urgent",
            &["only PRIO", "only [ Urgent ]"],
        ),
        (
            "a list in brackets",
            paths,
            "paths \"docs\", \"README.md\"",
            &["paths [ \"docs\", \"README.md\" ]"],
        ),
        (
            "a map",
            manual,
            "env { LOG: \"info — 日本\" }",
            &["env ENV"],
        ),
        (
            "a struct",
            tracker,
            "workspace tracker.Workspace{ api_key: KEY, watch: [ Urgent ] }",
            &["workspace WS"],
        ),
        (
            "a string",
            manual,
            "description \"日本 ✓\"",
            &["description DESC"],
        ),
        ("a number", queue, "capacity 2", &["capacity CAP"]),
        ("a duration", interval, "every 5m", &["every EVERY"]),
        ("a bool", manual, "autostart false", &["autostart OFF"]),
        ("nil", tracker, "assignee nil", &["assignee NOBODY"]),
        (
            "an optional string",
            tracker,
            "assignee \"ops — 運用\"",
            &["assignee OPS"],
        ),
        (
            "a lone item of a list",
            paths,
            "paths \"docs\"",
            &["paths [ \"docs\" ]"],
        ),
    ];
    // One directory for every tree, so the code each one holds is read from the same path.
    let dir = config_dir(&[]);
    let installed = [provider(dir.path(), "@test/tracker")];
    let build = |body: &str, line: &str| {
        let src = format!("{SPELLED_HEADER}\n{}", body.replace('@', line));
        fs::write(dir.path().join("daemon.afk"), src).expect("write daemon.afk");
        let program = build_ir(dir.path(), &installed, &[("AFKD_OPS", "ops — 運用")])
            .unwrap_or_else(|errors| panic!("{line}: expected a clean build, got:\n{errors}"));
        let config = afkd_lang::lower(&program)
            .unwrap_or_else(|errors| panic!("{line}: expected it to lower, got {errors:?}"));
        let settings = if body.starts_with("lane") {
            program
                .queues
                .iter()
                .find(|q| q.origin.identity == "lane")
                .expect("the lane queue")
                .settings
                .clone()
        } else {
            service(&program, "site").clone()
        };
        (settings, config)
    };
    for (kind, body, bare, coded) in rows {
        let (settings, config) = build(body, bare);
        for line in coded {
            let (coded_settings, coded_config) = build(body, line);
            assert_eq!(coded_settings, settings, "{kind}: {line} builds as {bare}");
            assert_eq!(coded_config, config, "{kind}: {line} lowers as {bare}");
        }
    }
    // Written in full or as a constant holds it, a word is a word, and a list of them a list
    // of words.
    let word = |word: &str| SettingValue::Word(word.into());
    for (body, line, key, value) in [
        (
            tracker,
            "min_priority tracker.Priority.Urgent",
            "min_priority",
            word("Urgent"),
        ),
        (tracker, "min_priority PRIO", "min_priority", word("Urgent")),
        (
            tracker,
            "only PRIOS",
            "only",
            SettingValue::List(vec![word("Urgent"), word("High")]),
        ),
        (
            tracker,
            "only PRIO",
            "only",
            SettingValue::List(vec![word("Urgent")]),
        ),
        (
            daily,
            "day time.Weekday.Mon, FRI",
            "day",
            SettingValue::List(vec![word("Mon"), word("Fri")]),
        ),
        (
            daily,
            "day DAYS",
            "day",
            SettingValue::List(vec![word("Mon"), word("Fri")]),
        ),
        (
            hourly,
            "day DAYS",
            "day",
            SettingValue::List(vec![word("Mon"), word("Fri")]),
        ),
        (
            daily,
            "day FRI",
            "day",
            SettingValue::List(vec![word("Fri")]),
        ),
    ] {
        assert_eq!(build(body, line).0.get(key), Some(&value), "{line}");
    }
}

#[test]
fn a_plugin_kinds_own_tools_key_lowers_as_a_setting() {
    const CASE: &str = "tests/conformance/agents/a_plugin_kinds_own_tools_key_is_a_setting";
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(CASE);
    let read = |path: &str| {
        fs::read_to_string(root.join(path)).unwrap_or_else(|err| panic!("{path}: {err}"))
    };
    let shadow = StandIn {
        install: "@acme/shadow".into(),
        shape: PluginShape::Provider,
        manifest: read("plugins/@acme/shadow/afkd-plugin.toml"),
        skills: Vec::new(),
    };
    let plugins = Plugins::new(&[shadow], support::agents()).unwrap_or_else(|err| panic!("{err}"));
    let (found, program) = build_tree(
        &[(ENTRY_FILE.into(), read("daemon.afk"))],
        &plugins,
        &|_| None,
        None,
    );
    let Some(program) = program else {
        panic!("expected a clean build, got:\n{found:#?}");
    };
    let scout = program
        .agents
        .iter()
        .find(|a| a.origin.identity == "scout")
        .expect("the scout agent");
    let strings = vec![text("web"), text("maps — 日本")];
    assert_eq!(
        scout.settings.get("tools"),
        Some(&SettingValue::Value(Value::List(strings)))
    );
    assert!(scout.tools.is_empty(), "scout has no procs as tools");
    // A local agent's `~tools` is set over the agent as the call runs, as any other
    // setting written in code is, and is no list of tools.
    let local = &slot(service(&program, "survey"), "on_run")[0];
    let list = Expr::List(vec![Expr::Value(text("web"))]);
    assert_eq!(made_args(local), [("tools", &list)]);
    let consult = program
        .procs
        .iter()
        .find(|p| p.origin.identity == "consult")
        .expect("the consult proc");
    let names = Expr::Local("names".into());
    assert_eq!(made_args(&consult.code.body.stmts[0]), [("tools", &names)]);
}

#[test]
fn a_block_agent_in_a_procs_block_lowers_under_its_owner_with_its_settings_and_tools() {
    // A block agent in a slot's block lowers under `site::on_run::critic`, owned by the slot it is
    // declared in, with its settings, its reply shape and its tools.
    let config = |inner: &str| {
        format!(
            r##"import "afkd"; import "svc:manual"; import "ai:claude"

/// The critic's verdict.
Verdict :: struct {{ ok: bool, notes: str }}

/// Runs one make target.
///
/// Parameters:
///   name : The make target — lint or test.
///
/// Returns whether it passed.
run_check :: proc(name: str) -> bool {{
  name == "lint"
}}

EFFORT :: claude.Effort.High

site :: service(manual) {{
  jail unconfined
  on_run proc(run: afkd.Run) {{
{inner}
    match ask critic[Verdict]("review the diff — 差分") {{
      Ok(verdict) => $ echo "#{{verdict.notes}}"
      Err(e) => fail("critic: #{{e.message}}")
    }}
    $ echo "#{{ok(ask helper("help")) ?? ""}}"
  }}
}}
"##
        )
    };
    let block = config(
        r#"    critic :: agent(claude) {
      model           "opus — 日本"
      effort          EFFORT
      permission_mode Dont_Ask
      allow           "Read", "Grep", "Bash(make *)"
      session         Shared
      tools           run_check
    }
    helper :: agent(claude) {
      timeout 30m
      effort  High
      skills  "review"
    }"#,
    );
    let program = ir_of(&block, &[]);
    let agents: Vec<_> = program
        .agents
        .into_iter()
        .map(|agent| {
            let Origin { identity, line, .. } = agent.origin;
            (
                identity,
                line,
                agent.kind,
                agent.settings,
                agent.reply,
                agent.tools,
            )
        })
        .collect();
    assert_eq!(agents.len(), 2, "both agents lower: {agents:?}");
    let identities: Vec<&str> = agents.iter().map(|a| a.0.as_str()).collect();
    assert_eq!(identities, ["site::on_run::critic", "site::on_run::helper"]);
    assert!(
        agents.iter().all(|agent| agent.4.is_none()),
        "an agent carries no reply type, its calls name theirs"
    );
    assert_eq!(agents[0].5.len(), 1, "the critic calls run_check as a tool");
    let keys = |settings: &Settings| -> Vec<String> {
        settings.entries.iter().map(|e| e.key.clone()).collect()
    };
    assert_eq!(
        keys(&agents[0].3),
        ["model", "effort", "permission_mode", "allow", "session"]
    );
    assert_eq!(keys(&agents[1].3), ["timeout", "effort", "skills"]);
}
