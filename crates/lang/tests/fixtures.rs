//! The spec's two worked examples parse without an error: its selfdev package tree
//! and the v2 half of its before-and-after pair, copied under `fixtures/` with the
//! tracker plugin renamed `kanban` and no `package` lines, since each file's directory
//! names its package. This file checks both, and `ir.rs` builds them.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use afkd_lang::ast::{
    DeclValue, DefKind, ExprKind, ForIter, ImportKind, Item, SettingValue, StmtKind, TypeKind,
    UnaryOp,
};
use afkd_lang::{parse, Parsed};

use crate::support::{self, assert_typecheck, config_dir, provider};

const MAIN: &str = include_str!("fixtures/selfdev/daemon.afk");
const QUEUES: &str = include_str!("fixtures/selfdev/shared/queues.afk");
const SELFDEV: &str = include_str!("fixtures/selfdev/selfdev/selfdev.afk");
const BEFORE_AFTER: &str = include_str!("fixtures/before_after.afk");

/// The environment §24's selfdev fixture reads.
const SELFDEV_ENV: [(&str, &str); 4] = [
    ("HOME", "/home/user"),
    ("KANBAN_API_KEY", "key"),
    ("KANBAN_TOKEN", "token"),
    ("GH_TOKEN", "ghp_x"),
];

#[track_caller]
fn parse_clean(src: &str) -> Parsed {
    let parsed = parse(src, support::agents());
    assert!(
        parsed.diagnostics.is_empty(),
        "{}",
        support::parse_diagnostics(src)
    );
    parsed
}

/// Each top-level declaration's name and what it declares, as `name kind`.
fn outline(parsed: &Parsed) -> Vec<String> {
    parsed
        .file
        .items
        .iter()
        .map(|item| {
            let Item::Decl(decl) = item else {
                panic!("unexpected item {item:?}");
            };
            let kind = match &decl.value {
                DeclValue::Const(_) => "const".to_owned(),
                DeclValue::Proc(_) => "proc".to_owned(),
                DeclValue::Struct(_) => "struct".to_owned(),
                DeclValue::Enum(_) => "enum".to_owned(),
                DeclValue::Alias(_) => "alias".to_owned(),
                DeclValue::StructBody(decl) => decl.header.segments[0].name.clone(),
                DeclValue::Def(def) => match &def.arg {
                    Some(arg) => format!("{}({})", def.kind.as_str(), arg.segments[0].name),
                    None => def.kind.as_str().to_owned(),
                },
            };
            format!("{} {kind}", decl.name.name)
        })
        .collect()
}

/// The dump of the one top-level declaration `name`, from `support::tree`.
fn excerpt(src: &str, name: &str) -> String {
    let tree = support::tree(src);
    let mut lines = tree
        .lines()
        .skip_while(|l| !l.starts_with(&format!("{name} ::")));
    let first = lines.next().expect("the declaration is in the tree");
    std::iter::once(first)
        .chain(lines.take_while(|l| l.starts_with(' ')))
        .fold(String::new(), |mut out, l| {
            let _ = writeln!(out, "{l}");
            out
        })
}

#[test]
fn the_complete_example_parses_clean() {
    let main = parse_clean(MAIN);
    assert_eq!(main.file.imports[0].path, "selfdev");

    let queues = parse_clean(QUEUES);
    assert_eq!(outline(&queues), ["develop queue", "discuss queue"]);

    let selfdev = parse_clean(SELFDEV);
    let file = &selfdev.file;
    let imports: Vec<_> = file
        .imports
        .iter()
        .map(|i| (i.path.as_str(), i.kind, i.alias.is_some()))
        .collect();
    assert_eq!(
        imports,
        [
            ("afkd", ImportKind::Std, false),
            ("ai:claude", ImportKind::Std, false),
            ("std:duration", ImportKind::Std, false),
            ("std:env", ImportKind::Std, false),
            ("std:fs", ImportKind::Std, false),
            ("std:git", ImportKind::Std, false),
            ("@test/kanban", ImportKind::Plugin, false),
            ("shared", ImportKind::Package, false),
        ]
    );
    assert_eq!(
        outline(&selfdev),
        [
            "HOME const",
            "PROMPTS const",
            "REPO const",
            "PLUGINS const",
            "PNPM_STORE const",
            "KANBAN_BOARD const",
            "KANBAN_API_KEY const",
            "KANBAN_TOKEN const",
            "GH_TOKEN const",
            "GIT_WRITES const",
            "builder agent(claude)",
            "critic agent(claude)",
            "repo_jail jail",
            "prep proc",
            "Verdict enum",
            "prompt proc",
            "gate proc",
            "plan proc",
            "implement proc",
            "commit proc",
            "task proc",
            "develop service(kanban)",
            "DISCUSS_PROMPT const",
            "discusser agent(claude)",
            "discuss_task proc",
            "discuss service(kanban)",
        ]
    );

    // `develop`'s settings come out as values, a jitter, code slots and a map.
    let develop = file
        .items
        .iter()
        .find_map(|item| match item {
            Item::Decl(decl) if decl.name.name == "develop" => Some(decl),
            _ => None,
        })
        .unwrap();
    let DeclValue::Def(def) = &develop.value else {
        panic!("develop is a definition")
    };
    assert_eq!(def.kind, DefKind::Service);
    let settings = &def.body.as_ref().unwrap().settings;
    let setting = |key: &str| {
        &settings
            .iter()
            .find(|s| s.key.name == key)
            .unwrap_or_else(|| panic!("no setting {key}"))
            .value
    };
    assert!(matches!(setting("every"), SettingValue::Jitter { .. }));
    assert!(matches!(
        setting("queue"),
        SettingValue::Expr(e) if matches!(e.kind, ExprKind::Field { .. })
    ));
    let SettingValue::Slot(on_claim) = setting("on_claim") else {
        panic!("on_claim is a code slot")
    };
    let params: Vec<_> = on_claim
        .params
        .iter()
        .map(|p| (p.name.name.as_str(), p.ty.is_some()))
        .collect();
    assert_eq!(params, [("card", true)]);
    // Each action's result is matched: `match kanban.….(…) { Ok() => { }; Err(e) => fail(…) }`.
    assert_eq!(on_claim.body.stmts.len(), 2);
    assert!(on_claim.body.stmts.iter().all(|stmt| matches!(
        &stmt.kind,
        StmtKind::Match(m) if matches!(m.value.kind, ExprKind::Call { .. })
    )));
    let SettingValue::Slot(on_done) = setting("on_done") else {
        panic!("on_done is a code slot")
    };
    let params: Vec<_> = on_done
        .params
        .iter()
        .map(|p| p.name.name.as_str())
        .collect();
    assert_eq!(params, ["_run", "card", "outcome"]);
    let SettingValue::Expr(env) = setting("env") else {
        panic!("env is a map literal")
    };
    let ExprKind::Map(entries) = &env.kind else {
        panic!("env is a map literal")
    };
    let keys: Vec<_> = entries.iter().map(|e| e.key.name.as_str()).collect();
    assert_eq!(keys, ["GH_TOKEN", "PNPM_CONFIG_STORE_DIR"]);

    // `gate` returns a three-way choice.
    let gate = file
        .items
        .iter()
        .find_map(|item| match item {
            Item::Decl(decl) if decl.name.name == "gate" => Some(decl),
            _ => None,
        })
        .unwrap();
    let DeclValue::Proc(proc) = &gate.value else {
        panic!("gate is a proc")
    };
    // Its first parameter is the run, written with its qualified type.
    let TypeKind::Named(run) = &proc.params[0].ty.as_ref().unwrap().kind else {
        panic!("gate takes a run")
    };
    let run: Vec<_> = run.segments.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        (proc.params[0].name.name.as_str(), run),
        ("run", vec!["afkd", "Run"])
    );
    let [ret] = proc.rets.as_slice() else {
        panic!("gate returns one value")
    };
    let TypeKind::Named(verdict) = &ret.kind else {
        panic!("gate returns a named type")
    };
    assert_eq!(verdict.segments[0].name, "Verdict");
    let verdict = file
        .items
        .iter()
        .find_map(|item| match item {
            Item::Decl(decl) if decl.name.name == "Verdict" => Some(&decl.value),
            _ => None,
        })
        .unwrap();
    let DeclValue::Enum(verdict) = verdict else {
        panic!("Verdict is an enum")
    };
    let members: Vec<_> = verdict
        .members
        .iter()
        .map(|m| m.name.name.as_str())
        .collect();
    assert_eq!(members, ["Blocked", "Approved", "Rejected"]);
}

#[test]
fn the_complete_example_reads_as_written() {
    // One realistic excerpt through the whole pipeline: loop, sends, interpolated
    // paths, early returns and the enum return type.
    assert_eq!(
        excerpt(SELFDEV, "gate"),
        r##"gate :: proc(run: afkd.Run, phase: str, ~build: str, ~critique: str) -> Verdict
  for _ in 0..<3
    match (ask builder(prompt(build)))
      Ok(_) =>
        {block}
      Err(e) =>
        fail("builder: #{e.message}")
    if fs.is_file("#{run.scratch_dir}/#{phase}.blocked")
      return Blocked
    match (ask critic(prompt(critique)))
      Ok(_) =>
        {block}
      Err(e) =>
        fail("critic: #{e.message}")
    if fs.is_file("#{run.scratch_dir}/#{phase}.ok")
      return Approved
  Rejected
"##
    );
    // A `$` line continued with `\` is one statement, its text as the shell reads it.
    assert_eq!(
        excerpt(SELFDEV, "prep"),
        r#"prep :: proc()
  match git.fetch("origin", "master")
    Ok(_) =>
      {block}
    Err(fetched) =>
      fail("git fetch: #{fetched.message}")
  $ git reset --hard
  $ git checkout -B master origin/master
  $ rm -f $AFKD_SCRATCH_DIR/plan.md $AFKD_SCRATCH_DIR/*.ok \\\n      $AFKD_SCRATCH_DIR/*.blocked $AFKD_SCRATCH_DIR/*-feedback.md
"#
    );
    assert_eq!(
        excerpt(SELFDEV, "discuss_task"),
        r#"discuss_task :: proc()
  match git.fetch("origin", "master")
    Ok(_) =>
      {block}
    Err(fetched) =>
      fail("git fetch: #{fetched.message}")
  with git.worktree("origin/master")
    match (ask discusser(DISCUSS_PROMPT))
      Ok(_) =>
        {block}
      Err(e) =>
        fail("discusser: #{e.message}")
"#
    );
    // Slots name their parameters; the item is passed to each action explicitly.
    let develop = excerpt(SELFDEV, "develop");
    let hooks: String = develop
        .lines()
        .skip_while(|l| !l.starts_with("  on_claim"))
        .take_while(|l| !l.starts_with("  work_dir"))
        .fold(String::new(), |mut out, l| {
            let _ = writeln!(out, "{l}");
            out
        });
    assert_eq!(
        hooks,
        r#"  on_claim(card: kanban.Card)
    match kanban.add_member(card)
      Ok() =>
        {block}
      Err(added) =>
        fail("kanban.add_member: #{added.message}")
    match kanban.move_to(card, "In Progress", at=Top)
      Ok() =>
        {block}
      Err(moved) =>
        fail("kanban.move_to: #{moved.message}")
  on_done(_run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome)
    match kanban.move_to(card, "Review", at=Top)
      Ok() =>
        {block}
      Err(moved) =>
        fail("kanban.move_to: #{moved.message}")
    match kanban.comment(card, "afkd landed this card in #{duration.to_str(outcome.duration)}.")
      Ok() =>
        {block}
      Err(commented) =>
        fail("kanban.comment: #{commented.message}")
  on_park(_run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome)
    took := duration.to_str(outcome.duration)
    match kanban.comment(card, "parked after #{took}: waiting for a reply.")
      Ok() =>
        {block}
      Err(commented) =>
        fail("kanban.comment: #{commented.message}")
  on_fail(_run: afkd.Run, card: kanban.Card, _outcome: afkd.Outcome)
    match kanban.move_to(card, "Backlog", at=Bottom)
      Ok() =>
        {block}
      Err(moved) =>
        fail("kanban.move_to: #{moved.message}")
    match kanban.add_label(card, "Problem")
      Ok() =>
        {block}
      Err(labelled) =>
        fail("kanban.add_label: #{labelled.message}")
"#
    );
    assert!(
        develop.ends_with("  on_run(run: afkd.Run, _card: kanban.Card)\n    task(run)\n"),
        "{develop}"
    );
}

#[test]
fn the_before_and_after_example_parses_clean() {
    let parsed = parse_clean(BEFORE_AFTER);
    assert_eq!(
        outline(&parsed),
        [
            "REPO const",
            "repo_only jail",
            "builder agent(claude)",
            "critic agent(claude)",
            "task proc",
            "roadmap service(interval)",
        ]
    );
    let decl = |name: &str| {
        parsed
            .file
            .items
            .iter()
            .find_map(|item| match item {
                Item::Decl(decl) if decl.name.name == name => Some(&decl.value),
                _ => None,
            })
            .unwrap()
    };
    let DeclValue::Proc(task) = decl("task") else {
        panic!("task is a proc")
    };
    let stmts = &task.body.stmts;
    assert!(matches!(
        &stmts[0].kind,
        StmtKind::For(f) if matches!(f.head.iter, ForIter::Range { .. })
    ));
    assert!(matches!(
        &stmts[1].kind,
        StmtKind::If(i) if matches!(i.cond.kind, ExprKind::Unary { op: UnaryOp::Not, .. })
    ));
    assert!(matches!(stmts[2].kind, StmtKind::Shell(_)));
    let DeclValue::Def(roadmap) = decl("roadmap") else {
        panic!("roadmap is a definition")
    };
    let on_run = roadmap
        .body
        .as_ref()
        .unwrap()
        .settings
        .iter()
        .find(|s| s.key.name == "on_run")
        .unwrap();
    assert!(matches!(&on_run.value, SettingValue::Slot(slot) if slot.params.len() == 1));
    assert_eq!(
        excerpt(BEFORE_AFTER, "task"),
        r##"task :: proc(run: afkd.Run)
  for _ in 0..<3
    match (ask builder("Implement the next item in TODO.md."))
      Ok(_) =>
        {block}
      Err(e) =>
        fail("builder: #{e.message}")
    match (ask critic("Review the tree. Write review.ok to $AFKD_SCRATCH_DIR if sound."))
      Ok(_) =>
        {block}
      Err(e) =>
        fail("critic: #{e.message}")
    if fs.is_file("#{run.scratch_dir}/review.ok")
      break
  if (!fs.is_file("#{run.scratch_dir}/review.ok"))
    fail("the critic never signed off")
  $ git commit -am 'automated change'
"##
    );
}

#[test]
fn the_before_and_after_example_type_checks_clean() {
    let dir = config_dir(&[("daemon.afk", BEFORE_AFTER)]);
    assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn the_complete_example_checks_clean_against_the_kanban_double() {
    // §24 as a tree, the tracker renamed `kanban`: every agent, jail, lane and
    // service setting, the plugin's main kind and hooks with their parameters, procs
    // taking the run as `afkd.Run`, `session Per_Item` on an agent only claiming
    // services use, and the outcome in post-run hooks.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/selfdev");
    let installed = [provider(&root, "@test/kanban")];
    assert_typecheck(&root, &installed, &SELFDEV_ENV, "");

    // The same tree with `board` dropped from `develop`: the pass above is not vacuous.
    let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
    let selfdev = read("selfdev/selfdev.afk");
    let without_board = selfdev.replacen("  board        KANBAN_BOARD\n", "", 1);
    assert_ne!(selfdev, without_board);
    let dir = config_dir(&[
        ("daemon.afk", &read("daemon.afk")),
        ("shared/queues.afk", &read("shared/queues.afk")),
        ("selfdev/selfdev.afk", &without_board),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &SELFDEV_ENV,
        r#"selfdev/selfdev.afk:178:1: error: missing required setting "board" for service(kanban)
develop :: service(kanban) {
^^^^^^^
  hint: add board "…"
"#,
    );
}
