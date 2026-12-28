//! Local `::` definitions (reference §5.4): constants, structs, enums, agents, jails
//! and procs declared inside a proc's or slot's block, scoped to it, checked at load as
//! a top-level one is, and hoisted by the IR builder under `<owner>::<name>`. What each
//! loads and reports are cases in `conformance/procs/`; these tests pin the hoisting.

use afkd_lang::ast::DefKind;
use afkd_lang::ir::{Arg, Callee, DefRef, Expr, Iter, Program, SettingValue, StmtKind};
use afkd_lang::Value;

use crate::support::{build_ir, case_source, config_dir, provider, SettingsGet as _};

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

/// A daemon holding a tracker service `ship` with `slots` as its slots.
fn ship(slots: &str) -> String {
    format!(
        "import \"afkd\"\nimport \"ai:claude\"\nimport \"@test/kanban\"\n\n\
         ship :: service(kanban) {{\n  board \"b\"\n  api_key \"k\"\n  token \"t\"\n  pick_from \"Up\"\n  jail unconfined\n{slots}}}\n"
    )
}

/// The build of a tree whose `daemon.afk` is `src`, which imports the `@test/kanban` plugin.
fn tracker_build(src: &str) -> Result<Program, String> {
    let dir = config_dir(&[("daemon.afk", src)]);
    let installed = [provider(dir.path(), "@test/kanban")];
    build_ir(dir.path(), &installed, &[])
}

/// The IR of a tree whose `daemon.afk` is `src`, which imports the `@test/kanban` plugin.
#[track_caller]
fn tracker_ir(src: &str) -> Program {
    match tracker_build(src) {
        Ok(program) => program,
        Err(errors) => panic!("expected a clean build, got:\n{errors}"),
    }
}

/// The errors the build of a tree whose `daemon.afk` is `src` reports, as rendered.
#[track_caller]
fn tracker_errors(src: &str) -> String {
    match tracker_build(src) {
        Ok(_) => panic!("expected an error:\n{src}"),
        Err(errors) => errors,
    }
}

const ON_START: &str = "  on_start proc() {\n    critic :: agent(claude) { model \"sonnet\" }\n    _ = ask critic(\"begin — 始め\")\n  }\n";

const ON_RUN: &str = "  on_run proc(_run: afkd.Run, _card: kanban.Card) {\n    critic :: agent(claude) { model \"opus\" }\n    helper :: proc() {\n      _ = ask critic(\"help\")\n    }\n    _ = ask critic(\"run — 走る\")\n    helper()\n  }\n";

const ON_DONE: &str = "  on_done proc(_run: afkd.Run, _card: kanban.Card, _outcome: afkd.Outcome) {\n    critic := claude.agent(model=\"haiku\")\n    _ = ask critic(\"done — 終わり\")\n  }\n";

/// The identity of each agent and of each proc of `program`, in the order built.
fn local_identities(program: &Program) -> (Vec<String>, Vec<String>) {
    let agents = program.agents.iter().map(|a| a.origin.identity.clone());
    let procs = program.procs.iter().map(|p| p.origin.identity.clone());
    (agents.collect(), procs.collect())
}

#[test]
fn a_services_local_agents_are_named_by_the_slot_that_declares_them() {
    let program = tracker_ir(&ship(&format!("{ON_RUN}{ON_DONE}")));
    let (mut agents, procs) = local_identities(&program);
    agents.sort_unstable();
    assert_eq!(agents, ["ship::on_done::critic", "ship::on_run::critic"]);
    assert_eq!(procs, ["ship::on_run::helper"]);

    // Swapping the slots and adding one above them renames none, and adds its own.
    let program = tracker_ir(&ship(&format!("{ON_START}{ON_DONE}{ON_RUN}")));
    let (mut agents, procs) = local_identities(&program);
    agents.sort_unstable();
    assert_eq!(
        agents,
        [
            "ship::on_done::critic",
            "ship::on_run::critic",
            "ship::on_start::critic"
        ]
    );
    assert_eq!(procs, ["ship::on_run::helper"]);
    let marked = agents
        .iter()
        .chain(&procs)
        .filter(|name| name.contains('#'));
    assert_eq!(marked.count(), 0, "{agents:?} {procs:?}");
}

/// The 1-based line of the `nth` line of `text` that holds `marker`, from 0.
fn line_with(text: &str, marker: &str, nth: usize) -> usize {
    let lines = text.lines().enumerate();
    let found = lines.filter(|(_, line)| line.contains(marker)).nth(nth);
    found.expect("the marker is there").0 + 1
}

#[test]
fn two_locals_of_one_name_in_one_slot_or_proc_are_an_error_naming_both_lines() {
    let in_blocks = |one: &str, two: &str| {
        format!(
            "import \"ai:claude\"\n\nreview :: proc() {{\n  {{\n{one}  }}\n  {{\n{two}  }}\n}}\n"
        )
    };
    let agent = |model: &str| {
        format!("    critic :: agent(claude) {{ model \"{model}\" }}\n    _ = ask critic(\"x\")\n")
    };
    let local_proc = |word: &str| {
        format!("    helper :: proc() {{\n      $ echo {word}\n    }}\n    helper()\n")
    };
    let in_arms = "    if true {\n      critic :: agent(claude) { model \"a\" }\n      _ = ask critic(\"one\")\n    } else {\n      critic :: agent(claude) { model \"b\" }\n      _ = ask critic(\"two\")\n    }\n";
    let made = "    {\n      critic := claude.agent(model=\"a\")\n      _ = ask critic(\"one\")\n    }\n    {\n      critic := claude.agent(model=\"b\")\n      _ = ask critic(\"two\")\n    }\n";
    let slot = |body: &str| {
        let head = "  on_run proc(_run: afkd.Run, _card: kanban.Card) {\n";
        ship(&format!("{head}{body}  }}\n"))
    };
    let cases = [
        (
            in_blocks(&agent("a"), &agent("b")),
            "critic :: agent",
            "review",
        ),
        (slot(in_arms), "critic :: agent", "ship::on_run"),
        (slot(made), "critic := ", "ship::on_run"),
        (
            in_blocks(&local_proc("a"), &local_proc("b")),
            "helper :: proc",
            "review",
        ),
    ];
    for (src, marker, owner) in cases {
        let name = marker.split_whitespace().next().expect("a name");
        let (first, second) = (line_with(&src, marker, 0), line_with(&src, marker, 1));
        let errors = tracker_errors(&src);
        let at = format!("daemon.afk:{second}:");
        assert!(errors.contains(&at), "{at} in:\n{errors}");
        let headline = format!("error: \"{name}\" is declared twice in {owner}\n");
        assert!(errors.contains(&headline), "{headline} in:\n{errors}");
        let note = format!("note: first declared here (daemon.afk:{first})");
        assert!(errors.contains(&note), "{note} in:\n{errors}");
        let hint = "hint: rename one of them, or delete one";
        assert!(errors.contains(hint), "{hint} in:\n{errors}");
    }
}

/// The owner a load error names is written as the source has it: a file's `main` is `main`,
/// not its hidden `main~<escaped stem>` (§4.4), however the file is named, and a local proc
/// of it is `main::helper`.
#[test]
fn a_duplicate_in_a_files_main_names_the_owner_main_and_not_its_hidden_identity() {
    let agent = |model: &str| {
        format!("    critic :: agent(claude) {{ model \"{model}\" }}\n    _ = ask critic(\"x\")\n")
    };
    let helper = format!(
        "  helper :: proc() {{\n  {{\n{}  }}\n  {{\n{}  }}\n  }}\n  helper()\n",
        agent("a"),
        agent("b")
    );
    let blocks = format!("  {{\n{}  }}\n  {{\n{}  }}\n", agent("a"), agent("b"));
    let cases = [(blocks, "main"), (helper, "main::helper")];
    for (body, owner) in cases {
        let src = format!("import \"ai:claude\"\n\nmain :: proc(_args: list[str]) {{\n{body}}}\n");
        let dir = config_dir(&[
            ("daemon.afk", "import \"ai:claude\"\n"),
            ("deploy.v2.afk", &src),
        ]);
        let Err(errors) = build_ir(dir.path(), &[], &[]) else {
            panic!("expected an error:\n{src}");
        };
        let (first, second) = (
            line_with(&src, "critic :: agent", 0),
            line_with(&src, "critic :: agent", 1),
        );
        let at = format!("deploy.v2.afk:{second}:");
        assert!(errors.contains(&at), "{at} in:\n{errors}");
        let headline = format!("error: \"critic\" is declared twice in {owner}\n");
        assert!(errors.contains(&headline), "{headline} in:\n{errors}");
        let note = format!("note: first declared here (deploy.v2.afk:{first})");
        assert!(errors.contains(&note), "{note} in:\n{errors}");
        assert!(!errors.contains("main~"), "no hidden name in:\n{errors}");
    }
}

#[test]
fn locals_of_one_name_in_different_slots_or_procs_load() {
    // The same name in three slots of a service.
    let program = tracker_ir(&ship(&format!("{ON_START}{ON_RUN}{ON_DONE}")));
    assert_eq!(program.agents.len(), 3);

    // The same name in a proc and in a local proc it holds.
    let src = "import \"ai:claude\"\n\nreview :: proc() {\n  {\n    critic :: agent(claude) { model \"a\" }\n    _ = ask critic(\"one\")\n  }\n  {\n    helper :: proc() {\n      critic :: agent(claude) { model \"b\" }\n      _ = ask critic(\"two\")\n    }\n    helper()\n  }\n}\n";
    let (agents, procs) = local_identities(&ir_of(src));
    assert_eq!(agents, ["review::critic", "review::helper::critic"]);
    assert_eq!(procs, ["review::helper", "review"]);
}

/// `ship`'s `on_run` holding, after `above`, a proc written inline whose body is `inner`.
fn run_with_inline(above: &str, inner: &str) -> String {
    let head = "  on_run proc(_run: afkd.Run, _card: kanban.Card) {\n";
    let call = "    helper := proc() {\n";
    ship(&format!(
        "{head}{above}{call}{inner}    }}\n    helper()\n  }}\n"
    ))
}

#[test]
fn a_local_in_an_inline_proc_is_named_by_its_slot_and_not_by_the_procs_line() {
    let inner = "      critic :: agent(claude) { session Shared }\n      _ = ask critic(\"x\")\n";
    let above = "    $ echo one\n    $ echo two\n    $ echo three\n";
    let named = |program: &Program| {
        let (agents, procs) = local_identities(program);
        let inline = procs.iter().filter(|name| name.contains("proc@"));
        assert_eq!(inline.count(), 1, "{procs:?}");
        agents
    };
    let before = named(&tracker_ir(&run_with_inline("", inner)));
    assert_eq!(before, ["ship::on_run::critic"]);
    let after = named(&tracker_ir(&run_with_inline(above, inner)));
    assert_eq!(after, before);
}

#[test]
fn two_locals_of_one_name_in_a_slot_and_an_inline_proc_beside_it_are_an_error() {
    let inner = "      critic :: agent(claude) { model \"b\" }\n      _ = ask critic(\"x\")\n";
    let above = "    {\n      critic :: agent(claude) { model \"a\" }\n      _ = ask critic(\"y\")\n    }\n";
    let src = run_with_inline(above, inner);
    let first = line_with(&src, "critic :: agent", 0);
    let second = line_with(&src, "critic :: agent", 1);
    let errors = tracker_errors(&src);
    let at = format!("daemon.afk:{second}:");
    assert!(errors.contains(&at), "{at} in:\n{errors}");
    let headline = "error: \"critic\" is declared twice in ship::on_run\n";
    assert!(errors.contains(headline), "{headline} in:\n{errors}");
    let note = format!("note: first declared here (daemon.afk:{first})");
    assert!(errors.contains(&note), "{note} in:\n{errors}");
}
