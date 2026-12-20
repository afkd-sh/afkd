//! What the parser builds (reference §2-§6, §12): every declaration, setting and
//! statement form, §3.1's precedence, and the span each node keeps. The trees are
//! `support::tree` goldens, where every operator is parenthesised.

use std::fmt::Write as _;

use afkd_lang::ast::{
    AssignOp, BinaryOp, Block, DeclValue, Expr, ExprKind, Item, ParallelBody, SettingValue, Stmt,
    StmtKind, StrPart, TypeKind,
};
use afkd_lang::{format, lex, parse, FormatError, SourceFile, Span};
use proptest::prelude::*;

use crate::support;

/// Asserts `src` parses without an error into `tree`.
#[track_caller]
fn assert_tree(src: &str, tree: &str) {
    assert_eq!(support::parse_diagnostics(src), "", "for {src:?}");
    assert_eq!(support::tree(src), tree, "for {src:?}");
}

#[test]
fn a_test_block_is_an_item_with_its_name_and_its_span() {
    // `test` starts a test only at the top level before a string (§3.8): a declaration of
    // that name, which the resolver refuses, still parses as one.
    let src = "test \"rejects a full stop 日本\" {\n  _ = len(\"x\")\n}\n\ntest :: proc() {\n}\n";
    let parsed = parse(src, support::agents());
    assert_eq!(support::parse_diagnostics(src), "");
    let [Item::Test(test), Item::Decl(decl)] = parsed.file.items.as_slice() else {
        panic!("a test and a declaration: {:?}", parsed.file.items);
    };
    assert_eq!(test.name, "rejects a full stop 日本");
    let at = |span: Span| &src[span.start..span.end];
    assert_eq!(at(test.name_span), "\"rejects a full stop 日本\"");
    assert_eq!(
        at(test.span),
        "test \"rejects a full stop 日本\" {\n  _ = len(\"x\")\n}"
    );
    assert_eq!(test.body.stmts.len(), 1);
    assert_eq!(decl.name.name, "test");
    assert_eq!(
        support::tree(src),
        "test \"rejects a full stop 日本\"\n  _ = len(\"x\")\ntest :: proc()\n"
    );
}

/// The tree of a proc whose body is `body`, indented under it.
#[track_caller]
fn assert_body(body: &str, tree: &str) {
    let src = format!("p :: proc() {{\n{body}\n}}\n");
    let indented: String = tree.lines().fold(String::new(), |mut out, l| {
        let _ = writeln!(out, "  {l}");
        out
    });
    assert_tree(&src, &format!("p :: proc()\n{indented}"));
}

/// The tree of the constant `X :: expr`.
#[track_caller]
fn assert_expr(expr: &str, tree: &str) {
    assert_tree(&format!("X :: {expr}\n"), &format!("X :: {tree}\n"));
}

#[test]
fn imports() {
    let src = "import \"shared\"\nimport \"@test/kanban\"\nimport \"@test/board\" as board2\n";
    assert_eq!(
        support::tree(src),
        "import \"shared\" Package\nimport \"@test/kanban\" Plugin\nimport \"@test/board\" Plugin as board2\n"
    );
    assert_eq!(support::parse_diagnostics(src), "");
    // A `#!` line and comments may come before the imports.
    assert_tree(
        "#!/usr/bin/env afk\n// the entry file\n/* main */\nimport \"shared\"\n",
        "import \"shared\" Package\n",
    );
}

#[test]
fn a_call_argument_that_is_only_a_type_parses_as_one() {
    // Tokens that read as a type up to the argument's end, and not as a whole expression,
    // are a type (§3.7), positional or named; the checker says where one may stand.
    assert_expr("f(t, list[Row?])", "f(t, <type list[Row?]>)");
    assert_expr("f(t, (Row)?)", "f(t, <type Row?>)");
    assert_expr("f(shared.Box[Row]?, 1)", "f(<type shared.Box[Row]?>, 1)");
    assert_expr("f(t, T=list[Row?])", "f(t, T=<type list[Row?]>)");
    assert_expr("len(list[int]?)", "len(<type list[int]?>)");
    // An expression that also spells a type stays an expression: the resolver reads what
    // it names.
    assert_expr("f(t, list[Row])", "f(t, list[Row])");
    assert_expr("f(shared.Box[Row], 1)", "f(shared.Box[Row], 1)");
    assert_expr("f(x + 1, (y))", "f((x + 1), (y))");
    // What reads as neither keeps the expression's own error.
    for (src, error) in [
        ("X :: f(x[0]?)\n", "error: unexpected `?`"),
        ("X :: f(a b)\n", "error: missing `,` between arguments"),
        ("X :: f(\"a\" | \"b\")\n", "error: unexpected `|`"),
    ] {
        let found = support::parse_diagnostics(src);
        assert!(found.contains(error), "{src:?}: {found}");
        assert!(!found.contains("a type"), "{src:?}: {found}");
    }
}

#[test]
fn a_proc_with_a_block_parses_as_a_value_where_a_value_stands() {
    // An argument, after `:=`, a return, a struct field and a list item (§6.4).
    assert_expr(
        "f(xs, proc(n: str) -> bool { n })",
        "f(xs, <proc(n: str) -> bool; n>)",
    );
    assert_body(
        "keep := proc(n: str) -> bool { n }",
        "keep := <proc(n: str) -> bool; n>",
    );
    assert_body(
        "return proc(n: str) -> bool { n }",
        "return <proc(n: str) -> bool; n>",
    );
    assert_expr(
        "Hook{ name: \"日本\", test: proc(n: str) -> bool { n } }",
        "Hook{name: \"日本\", test: <proc(n: str) -> bool; n>}",
    );
    assert_expr(
        "[ proc() { f() }, proc() { g() } ]",
        "[<proc(); f()>, <proc(); g()>]",
    );
    // Its parameters may leave their types out, and on the right of `:=`, `=` or `return`
    // it may return several values, written bare.
    assert_expr(
        "list.filter(xs, proc(n) { n > 3 })",
        "list.filter(xs, <proc(n); (n > 3)>)",
    );
    assert_body(
        "return proc(a, b: int) -> int, str { return 1, \"x\" }",
        "return <proc(a, b: int) -> int, str; return 1, \"x\">",
    );
    assert_body(
        "split := proc(a, b: int) -> int, str { return 1, \"x\" }",
        "split := <proc(a, b: int) -> int, str; return 1, \"x\">",
    );
    // As an argument, a list item or a field it returns one type, and a list after it is
    // one error, with the rest of the list and the block still read.
    for src in [
        "f(proc(a, b: int) -> int, str { return 1, \"x\" })",
        "f(xs, proc(a, b: int) -> int, str { return 1, \"x\" })",
        "[ proc(a, b: int) -> int, str { return 1, \"x\" } ]",
        "Hook{ name: \"日本\", test: proc(a, b: int) -> int, str { return 1, \"x\" } }",
    ] {
        let found = support::parse_diagnostics(&format!("go :: proc() {{\n  _ = {src}\n}}\n"));
        assert_eq!(found.matches("error:").count(), 1, "{src}: {found}");
        assert!(
            found.contains("an inline proc here returns at most one type"),
            "{src}: {found}"
        );
        assert!(
            found.contains(
                "make it a local first, name := proc(a, b: int) -> int, str { … }, and pass name"
            ),
            "{src}: {found}"
        );
    }
    // It stands in a call among other arguments, and its block may span lines.
    assert_expr(
        "f(proc(n: str) -> bool {\n  m := n\n  m\n}, 2)",
        "f(<proc(n: str) -> bool; m := n; m>, 2)",
    );
    // A proc type with no block after it stays a type, as an argument, and so does one
    // before a map literal that a `,` or `)` ends it away from.
    assert_expr("f(proc(n: str) -> bool)", "f(<type proc(n: str) -> bool>)");
    assert_expr(
        "f(proc(n: str) -> bool, { a: 1 })",
        "f(<type proc(n: str) -> bool>, {a: 1})",
    );
    // A parameter with no type is still an error where a declared proc writes it.
    let found = support::parse_diagnostics("p :: proc(n) {\n}\n");
    assert!(
        found.contains("parameter `n` needs a type or a default"),
        "{found}"
    );
}

#[test]
fn the_brackets_before_a_call_hold_a_type_where_they_read_as_one() {
    // A bracket between a name and its call's arguments that reads as a type up to its `]`,
    // and not as a whole expression, is a type (§3.7): `json.decode[T](text)`.
    assert_expr(
        "json.decode[list[Row?]](t)",
        "json.decode[<type list[Row?]>](t)",
    );
    assert_expr("json.decode[Row?](t)", "json.decode[<type Row?>](t)");
    assert_expr("json.decode[(Row)?](t)", "json.decode[<type Row?>](t)");
    assert_expr(
        "j.decode[map[str, list[shared.Repo?]]?](t)",
        "j.decode[<type map[str, list[shared.Repo?]]?>](t)",
    );
    // An expression that also spells a type stays an expression, which the resolver reads
    // as a type after json.decode.
    assert_expr("json.decode[list[Row]](t)", "json.decode[list[Row]](t)");
    assert_expr("json.decode[Row](t)", "json.decode[Row](t)");
    assert_expr("json.decode[shared.Repo](t)", "json.decode[shared.Repo](t)");
    // So an index called at once stays an index of its expression.
    assert_expr("job.steps[i](x)", "job.steps[i](x)");
    assert_expr("shared.STEPS[i + 1](x)", "shared.STEPS[(i + 1)](x)");
    // A `T??` is a type whose extra mark is reported once.
    assert_eq!(
        support::tree("X :: json.decode[Row??](t)\n"),
        "X :: json.decode[<type Row?>](t)\n"
    );
    assert!(
        support::parse_diagnostics("X :: json.decode[Row??](t)\n")
            .contains("error: a type is optional once"),
        "the extra mark is reported"
    );
    // Brackets no call follows are an index's, which a type cannot be.
    for src in ["X :: xs[Row?]\n", "X :: json.decode[Row?]\n"] {
        let found = support::parse_diagnostics(src);
        assert!(found.contains("error: unexpected `?`"), "{src:?}: {found}");
    }
    // What reads as neither keeps the expression's own error.
    let found = support::parse_diagnostics("X :: json.decode[x[0]?](t)\n");
    assert!(found.contains("error: unexpected `?`"), "{found}");
}

#[test]
fn every_declaration_form() {
    let src = r#"REPO   :: "/srv/名前 🦀"
TRIES  :: 3
HOOK   :: env.get("HOOK_API") ?? "dev-hook"
heavy  :: queue { capacity 2 }
light  :: queue                 // 1 slot
work_jail :: jail {
  network []
}
open   :: jail
coder :: agent(claude) { model "opus"; effort High }
board  :: service(kanban.pr) {
  on_run proc(run: afkd.Run, pr: kanban.Pull_Request) { task(run, pr) }
}
ship   :: jail(work_jail)
retry  :: proc(cmd: str, tries := 3, ~pause: duration = 5s, ~into: str) -> bool {
  return true
}
names  :: proc() -> list[str] { return [ ] }
pick   :: proc(a: claude.Agent, b: claude.Agent, m: map[str, list[int]]) -> claude.Agent { return b }
Target :: enum { Staging, Production }
Verdict :: enum {
  Ok,   // shipped
  // a critic said no
  No,
}
gate   :: proc(target: Target) -> Verdict { return Ok }
task   :: proc(run: afkd.Run, pr: kanban.Pull_Request) { }
daemon {
  runs_dir "/srv/afkd/runs"
  password nil
}
"#;
    assert_tree(
        src,
        r#"REPO :: "/srv/名前 🦀"
TRIES :: 3
HOOK :: (env.get("HOOK_API") ?? "dev-hook")
heavy :: queue
  capacity 2
light :: queue
work_jail :: jail
  network []
open :: jail
coder :: agent(claude)
  model "opus"
  effort High
board :: service(kanban.pr)
  on_run(run: afkd.Run, pr: kanban.Pull_Request)
    task(run, pr)
ship :: jail(work_jail)
retry :: proc(cmd: str, tries := 3, ~pause: duration = 5s, ~into: str) -> bool
  return true
names :: proc() -> list[str]
  return []
pick :: proc(a: claude.Agent, b: claude.Agent, m: map[str, list[int]]) -> claude.Agent
  return b
Target :: enum { Staging, Production }
Verdict :: enum { Ok, No }
gate :: proc(target: Target) -> Verdict
  return Ok
task :: proc(run: afkd.Run, pr: kanban.Pull_Request)
daemon
  runs_dir "/srv/afkd/runs"
  password nil
"#,
    );
}

#[test]
fn settings_values_jitter_maps_code_and_nested_bodies() {
    let src = r##"s :: service(interval) {
  every 1m~3m
  effort High
  deny  [ "Edit", "Bash(git push *)" ]
  read_write [
    REPO,
    "#{HOME}/.cargo/",
  ]
  env { GH_TOKEN: GH_TOKEN, "web-ui": "1" }
  labels {
    "needs review": 1,
    done:           2,
  }
  keys {
    global   { quit [ "ctrl-q" ] }
    overview {
      filter    [ "s" ]
      show_info [ ]
    }
    log { half_up [ "ctrl-b" ]; half_down [ "ctrl-f" ] }
  }
  extra { paths [ "/x" ] + TRUST }
  unset { }
  on_run proc(run: afkd.Run) {
    $ make
  }
}
"##;
    assert_tree(
        src,
        r##"s :: service(interval)
  every 1m~3m
  effort High
  deny ["Edit", "Bash(git push *)"]
  read_write [REPO, "#{HOME}/.cargo/"]
  env {GH_TOKEN: GH_TOKEN, "web-ui": "1"}
  labels {"needs review": 1, done: 2}
  keys {body}
    global {body}
      quit ["ctrl-q"]
    overview {body}
      filter ["s"]
      show_info []
    log {body}
      half_up ["ctrl-b"]
      half_down ["ctrl-f"]
  extra {body}
    paths (["/x"] + TRUST)
  unset {code}
  on_run(run: afkd.Run)
    $ make
"##,
    );
}

#[test]
fn a_jitter_range_is_lo_tilde_hi_with_or_without_spaces() {
    // §2.6: `~` joins the two ends; spaces around it are allowed and read the same.
    let tight = "poll :: service(interval) {\n  every 4m~7m\n}\n";
    let spaced = "poll :: service(interval) {\n  every 4m ~ 7m\n}\n";
    for src in [tight, spaced] {
        assert_tree(src, "poll :: service(interval)\n  every 4m~7m\n");
        let parsed = parse(src, support::agents());
        let Item::Decl(decl) = &parsed.file.items[0] else {
            panic!("poll is a declaration")
        };
        let DeclValue::Def(def) = &decl.value else {
            panic!("poll is a definition")
        };
        let setting = &def.body.as_ref().unwrap().settings[0];
        let SettingValue::Jitter { lo, hi, span } = &setting.value else {
            panic!("{src:?}: every is a jitter range")
        };
        let text = |span: Span| &src[span.start..span.end];
        assert_eq!((text(lo.span), text(hi.span)), ("4m", "7m"), "{src:?}");
        assert_eq!(text(*span), text(setting.value.span()), "{src:?}");
        assert!(text(*span).starts_with("4m") && text(*span).ends_with("7m"));
    }
}

#[test]
fn a_tilde_is_a_named_only_marker_in_params_and_a_jitter_range_in_a_setting() {
    // The two never meet, so position tells them apart (§2.6, §8.1).
    assert_tree(
        r#"wait :: proc(cmd: str, ~at: duration = 1m) -> bool {
  return true
}
poll :: service(interval) {
  every 4m~7m
  on_run proc() {
    wait("make — 構築", at=5m)
  }
}
"#,
        r#"wait :: proc(cmd: str, ~at: duration = 1m) -> bool
  return true
poll :: service(interval)
  every 4m~7m
  on_run()
    wait("make — 構築", at=5m)
"#,
    );
}

#[test]
fn to_is_an_ordinary_name() {
    // Not a keyword: a constant, a parameter, a local and a setting's value.
    assert_tree(
        "to :: 1\ngo :: proc(to: int) -> int {\n  to := to + 1\n  return to\n}\nnear :: service(interval) {\n  every to\n}\n",
        "to :: 1\ngo :: proc(to: int) -> int\n  to := (to + 1)\n  return to\nnear :: service(interval)\n  every to\n",
    );
}

#[test]
fn a_slot_parses_its_parameters_bare_or_typed() {
    // §12.6: `key proc(params) { … }`, each parameter with a written type, a qualified one
    // included; `_` skips one. The parser also reads a bare or missing one, which the
    // checker reports with the kind's signature. A key followed by a parenthesized value
    // is still a value.
    let src = r##"s :: service(kanban) {
  on_claim proc(card: kanban.Card) {
    kanban.move_to(card, "進行中 🚧", at=Top)
  }
  on_done proc(_, card, outcome: afkd.Outcome) { kanban.comment(card, "#{outcome.duration}") }
  on_run proc() { }
  on_fail proc(
    run: afkd.Run,
    card,
    outcome,
  ) {
    $ echo #{run.id}
  }
  timeout (1m)
  env ({ A: "b" })
}
t :: proc(run: afkd.Run, request: webhook.Request) -> list[kanban.Card] { fail() }
"##;
    assert_tree(
        src,
        r##"s :: service(kanban)
  on_claim(card: kanban.Card)
    kanban.move_to(card, "進行中 🚧", at=Top)
  on_done(_, card, outcome: afkd.Outcome)
    kanban.comment(card, "#{outcome.duration}")
  on_run()
  on_fail(run: afkd.Run, card, outcome)
    $ echo #{run.id}
  timeout (1m)
  env ({A: "b"})
t :: proc(run: afkd.Run, request: webhook.Request) -> list[kanban.Card]
  fail()
"##,
    );
    // The slot keeps where its parameter list and the whole slot are, for diagnostics.
    let parsed = parse(src, support::agents());
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Def(def) = &decl.value else {
        panic!("a definition");
    };
    let SettingValue::Slot(slot) = &def.body.as_ref().unwrap().settings[0].value else {
        panic!("a slot");
    };
    let text = |span: Span| &src[span.start..span.end];
    assert_eq!(text(slot.params_span), "(card: kanban.Card)");
    assert_eq!(text(slot.params[0].span), "card: kanban.Card");
    assert!(text(slot.span).starts_with("proc(card: kanban.Card) {\n"));
    assert!(text(slot.span).ends_with("🚧\", at=Top)\n  }"));
}

#[test]
fn code_slot_or_body_after_an_index() {
    // `key { IDENT [ … ] … }` looks past the `]`: a call, field or assignment through
    // the index is a code block, as in slots written without their proc,
    // which the checker reports ...
    let src = r#"ci :: service(interval) {
  every 1h
  on_run { builds[REPO]() }
  on_done { reviewers[REPO]("review #{DIRS["日本"]}") }
  on_start { hooks[REPO].run() }
  on_stop { counts[REPO] = counts[REPO] + 1 }
}
"#;
    assert_tree(
        src,
        r#"ci :: service(interval)
  every 1h
  on_run {code}
    builds[REPO]()
  on_done {code}
    reviewers[REPO]("review #{DIRS["日本"]}")
  on_start {code}
    hooks[REPO].run()
  on_stop {code}
    counts[REPO] = (counts[REPO] + 1)
"#,
    );
    // ... while a list followed by the end of the setting, a new line or a binary
    // operator is a nested body whose first value is that list.
    assert_tree(
        "x :: jail {\n  a { b [ \"c\" ] }\n  d {\n    e [ 1 ]\n    f 2\n  }\n  g { h [ \"/x\" ] + TRUST }\n}\n",
        "x :: jail\n  a {body}\n    b [\"c\"]\n  d {body}\n    e [1]\n    f 2\n  g {body}\n    h ([\"/x\"] + TRUST)\n",
    );
}

#[test]
fn a_compound_assignment_parses_with_its_operator_and_span() {
    // `<op>=` is not in the language (§4.4), but it parses, so the checker can name it.
    let src = "p :: proc() {\n  n *= 2\n  m[k] ??= v\n}\n";
    assert_eq!(support::parse_diagnostics(src), "");
    let parsed = parse(src, support::agents());
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Proc(proc) = &decl.value else {
        panic!("a proc");
    };
    let ops: Vec<_> = proc
        .body
        .stmts
        .iter()
        .map(|stmt| match &stmt.kind {
            StmtKind::Assign {
                op: AssignOp::Compound { op, span },
                ..
            } => (*op, &src[span.start..span.end]),
            _ => panic!("a compound assignment"),
        })
        .collect();
    assert_eq!(ops, [(BinaryOp::Mul, "*="), (BinaryOp::Coalesce, "??=")]);
}

#[test]
fn every_statement_form() {
    let body = r#"  verdict := gate("plan", "20-plan-build.md", "21-plan-critique.md")
  tries = tries - 1
  xs = [ item ]
  wait = wait - 1s
  m.key = value
  xs[0] = value
  if verdict == "blocked" {
    fail("card unimplementable as written - see card comment")
  } else if verdict == "rejected" {
    fail()
  } else {
    return
  }
  for v in xs { use(v) }
  for k, v in m { use(k, v) }
  for _ in 0..<3 {
    break
  }
  parallel {
    $ cargo clippy -- -D warnings
    {
      $ pnpm install
      $ pnpm build
    }
  }
  parallel(max=2) for check in CHECKS {
    sh(check, timeout=5m)
  }
  jailed repo_jail {
    with env.vars({ DEPLOY_ENV: target }) {
      sh("./deploy.sh", timeout=15m)
    }
  }
  reply := ask critic(`
    Is this diff safe to ship? Answer yes or no.
    `
  )
  ask coder("implement task/README.md, try #{attempt + 1} of #{tries}")
  $ touch #{path} $AFKD_SCRATCH_DIR/*.ok
  return reply.value == "yes""#;
    assert_body(
        body,
        r#"verdict := gate("plan", "20-plan-build.md", "21-plan-critique.md")
tries = (tries - 1)
xs = [item]
wait = (wait - 1s)
m.key = value
xs[0] = value
if (verdict == "blocked")
  fail("card unimplementable as written - see card comment")
else if (verdict == "rejected")
  fail()
else
  return
for v in xs
  use(v)
for k, v in m
  use(k, v)
for _ in 0..<3
  break
parallel
  $ cargo clippy -- -D warnings
  {block}
    $ pnpm install
    $ pnpm build
parallel(max=2) for check in CHECKS
  sh(check, timeout=5m)
jailed repo_jail
  with env.vars({DEPLOY_ENV: target})
    sh("./deploy.sh", timeout=15m)
reply := (ask critic(`Is this diff safe to ship? Answer yes or no.`))
(ask coder("implement task/README.md, try #{(attempt + 1)} of #{tries}"))
$ touch #{path} $AFKD_SCRATCH_DIR/*.ok
return (reply.value == "yes")"#,
    );
}

#[test]
fn jailed_is_a_statement_and_a_value_naming_a_jail_bare_or_through_its_package() {
    // §8.2: `jailed NAME { }` where a statement stands, and where a value does, its last
    // line the value; the name is a bare one or a package's and a `.name` of it.
    assert_body(
        "jailed work_jail {\n  $ make\n}\nreport := jailed ops.locked {\n  $ cargo test\n  \"日本 ✓\"\n}\nreturn jailed work_jail { report }",
        "jailed work_jail\n  $ make\nreport := <jailed ops.locked; $ cargo test; \"日本 ✓\">\nreturn <jailed work_jail; report>",
    );
}

#[test]
fn parallel_is_a_value_where_an_expression_stands_and_a_statement_at_a_line_start() {
    // §4.11: `parallel` gives its branches' values where a value stands, on the right of a
    // `:=` or a `=`; one that starts a line stays a statement.
    let src = "p :: proc() {\n  web, api := parallel {\n    build(\"web\")\n    {\n      $ cargo build\n      fs.read_file(\"report.txt\")\n    }\n  }\n  reports := parallel(max=4) for site in sites { fetch(site) }\n  parallel {\n    $ make\n  }\n}\n";
    let parsed = parse(src, support::agents());
    assert_eq!(support::parse_diagnostics(src), "");
    let [Item::Decl(decl)] = parsed.file.items.as_slice() else {
        panic!("one proc: {:?}", parsed.file.items);
    };
    let DeclValue::Proc(proc) = &decl.value else {
        panic!("a proc: {:?}", decl.value);
    };
    let [many, one, statement] = proc.body.stmts.as_slice() else {
        panic!("three statements: {:?}", proc.body.stmts);
    };
    let StmtKind::LetMany { names, value } = &many.kind else {
        panic!("a destructuring: {:?}", many.kind);
    };
    assert_eq!(names.len(), 2);
    let ExprKind::Parallel(parallel) = &value.kind else {
        panic!("a parallel value: {:?}", value.kind);
    };
    assert!(parallel.max.is_none());
    assert!(matches!(&parallel.body, ParallelBody::Block(block) if block.stmts.len() == 2));
    assert!(src[value.span.start..value.span.end].starts_with("parallel {"));
    let StmtKind::Let { value, .. } = &one.kind else {
        panic!("a local: {:?}", one.kind);
    };
    let ExprKind::Parallel(parallel) = &value.kind else {
        panic!("a parallel value: {:?}", value.kind);
    };
    assert!(parallel.max.is_some());
    assert!(matches!(&parallel.body, ParallelBody::For(_)));
    assert!(matches!(
        &statement.kind,
        StmtKind::Parallel {
            max: None,
            body: ParallelBody::Block(_)
        }
    ));
    assert_body(
        "web, api := parallel {\n  build(\"web\")\n  {\n    $ cargo build\n    fs.read_file(\"r.txt\")\n  }\n}\nreports := parallel(max=4) for site in sites { fetch(site) }\nparallel {\n  $ make\n}",
        "web, api := <parallel; build(\"web\"); {block}; $ cargo build; fs.read_file(\"r.txt\")>\nreports := <parallel(max=4) for site in sites; fetch(site)>\nparallel\n  $ make",
    );
}

#[test]
fn jailed_takes_only_a_name_after_it() {
    // What follows `jailed` is a name, not an expression: anything else is refused where it
    // stands, with the same words, and the line's `{ }` is not read as a literal.
    for after in [
        "(box) { }",
        "\"box\" { }",
        "{ }",
        "ops. { }",
        "ops.1 { }",
        "box.1 { }",
    ] {
        let text = support::parse_diagnostics(&format!("p :: proc() {{\n  jailed {after}\n}}\n"));
        assert!(
            text.contains("error: expected a jail's name after `jailed`, found "),
            "{after}: {text}"
        );
    }
    let text = support::parse_diagnostics("p :: proc() {\n  jailed (box) { }\n}\n");
    assert!(
        text.contains("found `(`") && text.contains("hint: name a declared jail"),
        "{text}"
    );
}

#[test]
fn fail_written_as_a_keyword_reads_as_the_call() {
    // `fail` written as a keyword (reference §4.9) is an error each time, whose hint writes the
    // call (`conformance/syntax/fail_is_a_call.afk`), and it still reads as that call, so the
    // checker reports nothing more; `fmt` refuses it.
    let keyword = r#"import "afkd"

p :: proc(run: afkd.Run) {
  fail "失敗 ✗ #{run.id}"
  fail `
    日本 — the critic said no
    `
  if run.id == "" { fail }
  fail; fail
  fail
}
"#;
    let call = r#"import "afkd"

p :: proc(run: afkd.Run) {
  fail("失敗 ✗ #{run.id}")
  fail(`
    日本 — the critic said no
    `
  )
  if run.id == "" { fail() }
  fail(); fail()
  fail()
}
"#;
    assert_eq!(support::tree(keyword), support::tree(call));
    assert!(matches!(
        format(keyword, support::agents()),
        Err(FormatError::Syntax(_))
    ));
}

#[test]
fn several_return_values_and_destructurings() {
    assert_tree(
        r#"split :: proc(s: str) -> str, list[int] {
  head, _ := split(s)
  m.k, xs[i], _ = (split(s))
  _ = sh("cargo fmt --check")
  return "日本 x", [ 1, 2 ]
}
"#,
        r#"split :: proc(s: str) -> str, list[int]
  head, _ := split(s)
  m.k, xs[i], _ = (split(s))
  _ = sh("cargo fmt --check")
  return "日本 x", [1, 2]
"#,
    );
    // One type in parentheses is the one-value form, multi-line with its trailing `,`.
    let one = |src: &str| match &parse(src, support::agents()).file.items[0] {
        Item::Decl(decl) => decl.value.clone(),
        Item::Daemon(_) | Item::Test(_) => panic!("a declaration"),
    };
    let (DeclValue::Proc(paren), DeclValue::Proc(bare)) = (
        one("f :: proc() -> (int) {\n  return 1\n}\n"),
        one("f :: proc() -> int {\n  return 1\n}\n"),
    ) else {
        panic!("two procs")
    };
    assert_eq!(paren.rets.len(), 1);
    assert_eq!(paren.rets[0].kind, bare.rets[0].kind);
    assert_tree(
        "f :: proc() -> str, int {\n  return \"\", 0\n}\n",
        "f :: proc() -> str, int\n  return \"\", 0\n",
    );
}

#[test]
fn a_return_list_is_bare_and_a_nested_proc_type_returns_one_type() {
    // An alias of two return types, and a proc of three.
    let src = "Pair_Source :: proc() -> int, str\n\n\
               convert_all_webms_to_mp4 :: proc(root: str) -> int, list[str], Pair_Source {\n}\n";
    assert_eq!(support::parse_diagnostics(src), "");
    let parsed = parse(src, support::agents());
    let [Item::Decl(alias), Item::Decl(convert)] = parsed.file.items.as_slice() else {
        panic!("two declarations");
    };
    let DeclValue::Alias(alias) = &alias.value else {
        panic!("an alias");
    };
    let TypeKind::Proc(sig) = &alias.ty.kind else {
        panic!("a proc type");
    };
    assert_eq!(sig.rets.len(), 2);
    let DeclValue::Proc(proc) = &convert.value else {
        panic!("a proc");
    };
    assert_eq!(proc.rets.len(), 3);

    // A proc type among the return types takes the one type after its own `->`; the
    // rest of the list is the outer proc's.
    let src = "f :: proc() -> int, list[str], proc() -> int, str {\n}\n";
    assert_eq!(support::parse_diagnostics(src), "");
    let parsed = parse(src, support::agents());
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Proc(proc) = &decl.value else {
        panic!("a proc");
    };
    assert_eq!(proc.rets.len(), 4);
    let TypeKind::Proc(inner) = &proc.rets[2].kind else {
        panic!("a proc type, not {:?}", proc.rets[2].kind);
    };
    assert_eq!(inner.rets.len(), 1);
    assert_eq!(proc.rets[3].kind, TypeKind::String);

    // In a parameter list it ends at its one type, and the next parameter is the proc's.
    let src = "g :: proc(f: proc(x: int) -> int, y: int) {\n}\n";
    assert_eq!(support::parse_diagnostics(src), "");
    let parsed = parse(src, support::agents());
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Proc(proc) = &decl.value else {
        panic!("a proc");
    };
    let names: Vec<&str> = proc.params.iter().map(|p| p.name.name.as_str()).collect();
    assert_eq!(names, ["f", "y"]);

    // Each type takes its own `?`: only the last one is optional.
    let src = "h :: proc() -> int, str? {\n}\n";
    assert_eq!(support::parse_diagnostics(src), "");
    let parsed = parse(src, support::agents());
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Proc(proc) = &decl.value else {
        panic!("a proc");
    };
    assert_eq!(proc.rets[0].kind, TypeKind::Int);
    assert!(matches!(proc.rets[1].kind, TypeKind::Optional(_)));
    assert_eq!(proc.rets.len(), 2);

    // Parentheses hold one type, so a list in them is the parenthesized type's own error.
    for src in [
        "f :: proc() -> (int, str) {\n}\n",
        "P :: proc() -> (int, str)\n",
    ] {
        let found = support::parse_diagnostics(src);
        assert!(
            found.contains("expected `)`, found `,`"),
            "{src:?}: {found}"
        );
        assert!(!found.contains("hint"), "{src:?}: {found}");
    }
}

#[test]
fn mut_marks_a_local_a_destructured_name_a_parameter_and_an_arm_place() {
    // §4.3, §4.14, §6.2: `mut` stands before the name it marks.
    let src = r"retry :: proc(mut tries: int, plain: str, ~pause := 5s) {
  mut n := 0
  mut hint: str? = nil
  a, mut b := split(plain)
  mut c, d := split(plain)
  match lookup(plain) {
    Ok(mut v) => v = v + 1
    Err(e) => fail(e)
  }
}
s :: service(interval) {
  on_run proc(run: afkd.Run, card) { }
}
";
    assert_tree(
        src,
        r"retry :: proc(mut tries: int, plain: str, ~pause := 5s)
  mut n := 0
  mut hint: str? = nil
  a, mut b := split(plain)
  mut c, d := split(plain)
  match lookup(plain)
    Ok(mut v) =>
      v = (v + 1)
    Err(e) =>
      fail(e)
s :: service(interval)
  on_run(run: afkd.Run, card)
",
    );
    // Each `mut` keeps the span of the word, for diagnostics.
    let parsed = parse(src, support::agents());
    let text = |span: Span| &src[span.start..span.end];
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Proc(proc) = &decl.value else {
        panic!("a proc");
    };
    assert_eq!(proc.params[0].mutable.map(text), Some("mut"));
    assert_eq!(proc.params[1].mutable, None);
    assert_eq!(proc.params[2].mutable, None);
    assert_eq!(proc.params[2].named_only.map(text), Some("~"));
    assert_eq!(text(proc.params[0].span), "mut tries: int");
    let lets: Vec<_> = proc
        .body
        .stmts
        .iter()
        .map(|stmt| match &stmt.kind {
            StmtKind::Let { mutable, .. } => vec![mutable.is_some()],
            StmtKind::LetMany { names, .. } => {
                names.iter().map(|bound| bound.mutable.is_some()).collect()
            }
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(
        lets,
        [
            vec![true],
            vec![true],
            vec![false, true],
            vec![true, false],
            Vec::new()
        ]
    );
}

#[test]
fn mut_in_any_other_place_is_one_error_and_the_name_still_parses() {
    // A constant, a loop variable, a field, `_` and an assignment: each reports the `mut`
    // once, with a hint that writes it without, and keeps what it marks.
    let src = r"mut LIMIT :: 3
Repo :: struct { mut url: str }
Box :: struct { mut size: int }
go :: proc(xs: list[int]) {
  for mut x in xs { use(x) }
  mut _ := f()
  mut y = 1
  mut f()
  mut LOCAL :: 2
}
";
    let diagnostics = support::parse_diagnostics(src);
    assert_eq!(diagnostics.matches("error:").count(), 8, "{diagnostics}");
    for hint in [
        "drop the mut: what :: declares never changes",
        "drop the mut: a field changes through the mut name that holds its struct",
        "drop the mut: a loop variable never changes; copy it into a local with mut copy := <name>",
        "drop the mut: _ binds nothing",
        "write mut before a name := declares: mut <name> := …",
    ] {
        assert!(diagnostics.contains(hint), "{hint}\n{diagnostics}");
    }
    assert_eq!(
        diagnostics
            .matches("`mut` marks only a local, an arm's binding or a parameter")
            .count(),
        8
    );
    assert_eq!(
        support::tree(src),
        "LIMIT :: 3\nRepo :: struct { url: str }\nBox :: struct { size: int }\ngo :: proc(xs: list[int])\n  for x in xs\n    use(x)\n  _ := f()\n  y = 1\n  f()\n  LOCAL :: 2\n"
    );
}

#[test]
fn mut_marks_a_call_s_argument_and_a_proc_type_s_parameter() {
    // §3.7, §2.7: a call passes a variable with `mut` before the argument's value, after a
    // name given to it, and a proc type marks the parameter it takes so.
    assert_expr("push(mut problems, \"x\")", "push(mut problems, \"x\")");
    assert_expr("f(xs=mut v)", "f(xs=mut v)");
    assert_expr(
        "f(mut card.labels, mut runs[i])",
        "f(mut card.labels, mut runs[i])",
    );
    assert_tree(
        "go :: proc(f: proc(mut xs: list[str], n: int, ~tag: str = _) -> int) {\n}\n",
        "go :: proc(f: proc(mut xs: list[str], n: int, ~tag: str = _) -> int)\n",
    );
    // The argument's span starts at its `mut`, or at its name; the `mut` keeps its own.
    let src = "go :: proc() {\n  push(mut problems, \"x\")\n  f(xs=mut v)\n}\n";
    let parsed = parse(src, support::agents());
    let text = |span: Span| &src[span.start..span.end];
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Proc(proc) = &decl.value else {
        panic!("a proc");
    };
    let args = |stmt: &Stmt| match &stmt.kind {
        StmtKind::Expr(Expr {
            kind: ExprKind::Call { args, .. },
            ..
        }) => args.clone(),
        _ => panic!("a call"),
    };
    let first = args(&proc.body.stmts[0]);
    assert_eq!(first[0].mutable.map(text), Some("mut"));
    assert_eq!(text(first[0].span), "mut problems");
    assert_eq!(first[1].mutable, None);
    let named = args(&proc.body.stmts[1]);
    assert_eq!(named[0].mutable.map(text), Some("mut"));
    assert_eq!(text(named[0].span), "xs=mut v");
    // A piped value is never `mut`.
    assert_expr("xs |> push(\"x\")", "push(xs, \"x\")");
}

#[test]
fn a_mut_parameter_is_positional_and_takes_no_default() {
    // §6.2, §2.7: it is the caller's variable, which a call always passes, so `~` and a default
    // are each reported, and the parameter keeps what it was written with.
    let diagnostics = support::parse_diagnostics("f :: proc(mut ~xs: list[str]) {\n}\n");
    assert_eq!(diagnostics.matches("error:").count(), 1, "{diagnostics}");
    assert!(
        diagnostics.contains("a mut parameter is positional"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("hint: drop the ~"), "{diagnostics}");
    let diagnostics = support::parse_diagnostics("f :: proc(mut xs: list[str] = [ ]) {\n}\n");
    assert_eq!(diagnostics.matches("error:").count(), 1, "{diagnostics}");
    assert!(
        diagnostics.contains("a mut parameter takes no default"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("hint: drop the default: mut xs: list[str]"),
        "{diagnostics}"
    );
    let diagnostics = support::parse_diagnostics("f :: proc(mut xs := [ \"日本\" ]) {\n}\n");
    assert_eq!(diagnostics.matches("error:").count(), 1, "{diagnostics}");
    assert!(
        diagnostics.contains("a mut parameter takes no default"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("hint: write its type in place of the default: mut xs: T"),
        "{diagnostics}"
    );
    // The same in a proc type, where `= _` is the default.
    let diagnostics =
        support::parse_diagnostics("g :: proc(f: proc(mut ~xs: list[str] = _)) {\n}\n");
    assert_eq!(diagnostics.matches("error:").count(), 2, "{diagnostics}");
    assert!(
        diagnostics.contains("a mut parameter is positional"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("a mut parameter takes no default"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("hint: drop the default: mut xs: list[str]"),
        "{diagnostics}"
    );
}

#[test]
fn a_slot_s_parameter_takes_no_mut() {
    // §10.3: a slot is passed copies. A `mut` on one written in place is reported and
    // dropped.
    let src = "s :: service(interval) {\n  on_run proc(mut run: afkd.Run, card) { }\n}\n";
    let diagnostics = support::parse_diagnostics(src);
    assert_eq!(diagnostics.matches("error:").count(), 1, "{diagnostics}");
    assert!(
        diagnostics.contains("a slot's parameter takes no mut"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("hint: copy it into a local with mut copy := run, and change that"),
        "{diagnostics}"
    );
    assert_eq!(
        support::tree(src),
        "s :: service(interval)\n  on_run(run: afkd.Run, card)\n"
    );
}

#[test]
fn optional_types_and_nil() {
    assert_tree(
        r#"check :: proc(path: str?, repos: list[str?]?, by: map[str, Repo?], ~hint: str? = nil) -> int, Problem? {
  if path != nil && by.x == nil {
    return 0, nil
  }
  return 1, Problem{ reason: path ?? "日本 missing", hint: nil }
}
"#,
        r#"check :: proc(path: str?, repos: list[str?]?, by: map[str, Repo?], ~hint: str? = nil) -> int, Problem?
  if ((path != nil) && (by.x == nil))
    return 0, nil
  return 1, Problem{reason: (path ?? "日本 missing"), hint: nil}
"#,
    );
    // The mark is part of the type's span, and one `?` wraps it once.
    let src = "f :: proc(x: list[str]?) {\n}\n";
    let Item::Decl(decl) = &parse(src, support::agents()).file.items[0] else {
        panic!("a declaration")
    };
    let DeclValue::Proc(proc) = &decl.value else {
        panic!("a proc")
    };
    let ty = proc.params[0].ty.as_ref().unwrap();
    assert_eq!(&src[ty.span.start..ty.span.end], "list[str]?");
    let TypeKind::Optional(inner) = &ty.kind else {
        panic!("an optional type")
    };
    assert!(matches!(inner.kind, TypeKind::List(_)));
}

#[test]
fn precedence_follows_the_table() {
    // `!` binds tighter than comparison, as in C.
    assert_expr("!a == b", "((!a) == b)");
    assert_expr("a || b && c == d", "(a || (b && (c == d)))");
    assert_expr("a && b || c", "((a && b) || c)");
    assert_expr("a ?? b == c", "((a ?? b) == c)");
    assert_expr("a + b ?? c", "((a + b) ?? c)");
    assert_expr("a ?? b ?? c", "((a ?? b) ?? c)");
    assert_expr("a - b - c", "((a - b) - c)");
    assert_expr("a + b * c - d / e", "((a + (b * c)) - (d / e))");
    assert_expr("a - -b", "(a - (-b))");
    assert_expr("-a.b", "(-a.b)");
    // `in` still parses at comparison level, only so the checker can refuse it with
    // the call to write (§6.3).
    assert_expr("x in xs && !(y in ys)", "((x in xs) && (!((y in ys))))");
    assert_expr("env.get(\"X\") ?? \"d\"", "(env.get(\"X\") ?? \"d\")");
    assert_expr("(a + b) * c", "(((a + b)) * c)");
    // `|>` sits between `+ -` and `??`, folds left, and hands its left side to the call on
    // its right as that call's first argument (§6.8); `!` stays tighter.
    assert_expr("a |> f |> g", "g(f(a))");
    assert_expr("xs + ys |> list.sort", "list.sort((xs + ys))");
    assert_expr("s |> int.from_str |> ok ?? 0", "(ok(int.from_str(s)) ?? 0)");
    assert_expr("xs |> len == 0", "(len(xs) == 0)");
    assert_expr("!(xs |> list.contains(x))", "(!(list.contains(xs, x)))");
    assert_expr("!xs |> f", "f((!xs))");
    // Postfix binds tightest, in any run.
    assert_expr("develop.1", "develop.1");
    assert_expr(
        "pick(\"x\", timeout=5m).name",
        "pick(\"x\", timeout=5m).name",
    );
    assert_expr("m[k].f(x)[0]", "m[k].f(x)[0]");
    assert_expr(
        "TRUST + [ \"/etc/resolv.conf\" ]",
        "(TRUST + [\"/etc/resolv.conf\"])",
    );
}

#[test]
fn a_pipe_parses_to_the_call_written_out() {
    // The left side goes in as the first positional argument, in front of any the call
    // writes (§6.8), so the tree is the written-out call's. A line starting with `|>`
    // continues the one before, past a comment line (§2.3).
    for (piped, written) in [
        ("x |> f", "f(x)"),
        ("x |> f(a, b=c)", "f(x, a, b=c)"),
        ("p |> critic", "critic(p)"),
        (
            "match lines[1] |> str.trim |> int.from_str {\n  Ok(kib) => kib\n  Err(_) => fail(\"df printed no figure: #{out}\")\n}",
            "match int.from_str(str.trim(lines[1])) {\n  Ok(kib) => kib\n  Err(_) => fail(\"df printed no figure: #{out}\")\n}",
        ),
        (
            "n := lines[1]\n  |> str.trim\n  // then parse — 解析\n\n  |> int.from_str(base=10)\nm := n",
            "n := int.from_str(str.trim(lines[1]), base=10)\nm := n",
        ),
    ] {
        let piped = format!("p :: proc() {{\n{piped}\n}}\n");
        let written = format!("p :: proc() {{\n{written}\n}}\n");
        assert_eq!(support::parse_diagnostics(&piped), "", "for {piped:?}");
        assert_eq!(support::tree(&piped), support::tree(&written), "for {piped:?}");
    }
}

#[test]
fn an_arrow_to_an_agent_is_one_error_whose_hint_writes_the_call() {
    // An agent is asked with its prompt (§7.3): `<-` is reported at the arrow with the
    // call it means, copied from the source, and the whole stands as one error node, so
    // nothing more is reported. An agent through an index reaches it as a statement, a
    // part over several lines shows as `…`, and a prompt that does not parse as `prompt`.
    for (body, tree, hint) in [
        ("x := a <- b ?? c", "x := <error>", "a(b ?? c)"),
        (
            "reviewers[REPO] <- \"review — 査読 ✓\"",
            "<error>",
            "reviewers[REPO](\"review — 査読 ✓\")",
        ),
        (
            "r := (critic <- \"go\").value",
            "r := (<error>).value",
            "critic(\"go\")",
        ),
        (
            "r := critic <- `\n  Ship it? — 出荷?\n  `",
            "r := <error>",
            "critic(…)",
        ),
    ] {
        let src = format!("p :: proc() {{\n{body}\n}}\n");
        let found = support::parse_diagnostics(&src);
        assert_eq!(found.matches("error:").count(), 1, "{body:?}: {found}");
        assert!(
            found.starts_with(&format!("{}:2:", support::PATH))
                && found.contains(": error: unexpected `<-`\n"),
            "{body:?}: {found}"
        );
        assert!(
            found.contains(&format!(
                "hint: an agent is asked with its prompt: ask {hint}\n"
            )),
            "{body:?}: {found}"
        );
        assert_eq!(support::tree(&src), format!("p :: proc()\n  {tree}\n"));
    }
    let found = support::parse_diagnostics("p :: proc() {\n  r := critic <- )\n}\n");
    assert!(
        found.contains("hint: an agent is asked with its prompt: ask critic(prompt)\n"),
        "{found}"
    );
    assert!(found.contains("error: expected an expression"), "{found}");
}

#[test]
fn ask_binds_to_the_call_it_stands_before_and_the_rest_applies_to_the_reply() {
    // `ask` is a level-1 primary that reads its operand's postfix run up to and including
    // the first argument list (§3.1, §7.3): `??` and `|>` bind looser, and `.field` and `[i]`
    // after the call read the asked result.
    assert_expr("ok(ask critic(p)) ?? \"\"", "(ok((ask critic(p))) ?? \"\")");
    assert_expr("ask c.critic(p).cost", "(ask c.critic(p)).cost");
    assert_expr(
        "ask crew.chat(\"and now?\")[0]",
        "(ask crew.chat(\"and now?\"))[0]",
    );
    assert_expr(
        "ask critic(p, model=\"opus\", timeout=2h)",
        "(ask critic(p, model=\"opus\", timeout=2h))",
    );
    assert_expr("ask critic(p) |> str.trim", "str.trim((ask critic(p)))");
    assert_expr("[ask critic(p)]", "[(ask critic(p))]");
    // The expression kinds: an `ask` over a call over a field, and its span from the word.
    let src = "X :: ask c.critic(p).cost\n";
    let parsed = parse(src, support::agents());
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Const(value) = &decl.value else {
        panic!("a constant");
    };
    let ExprKind::Field { base, .. } = &value.kind else {
        panic!("a field of the asked result: {value:?}");
    };
    let ExprKind::Ask(call) = &base.kind else {
        panic!("an ask under the field: {base:?}");
    };
    assert!(matches!(call.kind, ExprKind::Call { .. }), "{call:?}");
    assert_eq!(&src[base.span.start..base.span.end], "ask c.critic(p)");
    // A `match` takes the asked reply as its subject, as a statement and as a value.
    let src = "p :: proc() {\n  match ask critic(p) {\n    Ok(v) => stop()\n    Err(e) => stop()\n  }\n  x := match ask critic(p) {\n    Ok(v) => v\n    Err(e) => fail(e.message)\n  }\n}\nq :: proc() -> str {\n  return match ask critic(p) {\n    Ok(v) => v\n    Err(e) => fail(e.message)\n  }\n}\n";
    assert_eq!(support::parse_diagnostics(src), "");
    let parsed = parse(src, support::agents());
    let [Item::Decl(p), Item::Decl(q)] = parsed.file.items.as_slice() else {
        panic!("two procs");
    };
    let (DeclValue::Proc(p), DeclValue::Proc(q)) = (&p.value, &q.value) else {
        panic!("two procs");
    };
    let subject_is_asked = |stmt: &afkd_lang::ast::MatchStmt| matches!(&stmt.value.kind, ExprKind::Ask(call) if matches!(call.kind, ExprKind::Call { .. }));
    let StmtKind::Match(stmt) = &p.body.stmts[0].kind else {
        panic!("a match statement");
    };
    assert!(subject_is_asked(stmt));
    let StmtKind::Let { value, .. } = &p.body.stmts[1].kind else {
        panic!("a local");
    };
    let ExprKind::Match(stmt) = &value.kind else {
        panic!("a match value: {value:?}");
    };
    assert!(subject_is_asked(stmt));
    let StmtKind::Return(values) = &q.body.stmts[0].kind else {
        panic!("a return");
    };
    let ExprKind::Match(stmt) = &values[0].kind else {
        panic!("a match value: {:?}", values[0]);
    };
    assert!(subject_is_asked(stmt));
}

#[test]
fn a_missing_comma_before_an_ask_is_the_arguments_missing_comma() {
    // `ask` starts an expression, so an argument item that follows another with no `,` is
    // read as one and reported, not skipped.
    let found = support::parse_diagnostics("p :: proc() {\n  f(a ask critic(p))\n}\n");
    assert!(found.contains("error:"), "{found}");
    assert!(found.contains("`,`"), "{found}");
}

#[test]
fn literals_and_interpolation() {
    assert_expr(
        "[ 1_000, 500ms, 4h, true, false, self, -1 ]",
        "[1000, 500ms, 4h, true, false, self, (-1)]",
    );
    assert_expr("{ }", "{}");
    assert_expr(
        "[ 0.5, 3.0, 1_000.25, -0.92, 0.1 + 2.0 ]",
        "[0.5, 3.0, 1000.25, (-0.92), (0.1 + 2.0)]",
    );
    // `.` then a number after an expression is a copy index, never a float.
    assert_expr("svc.0.name", "svc.0.name");
    assert_expr(
        "\"try #{attempt + 1} of #{sh(\"n\").code}, ##{x}\"",
        "\"try #{(attempt + 1)} of #{sh(\"n\").code}, #{x}\"",
    );
    // Map literals span lines freely, a multi-line value included.
    assert_expr(
        "{\n  blog: { dir: \"/srv/blog\", host: \"blog.example.com\" },\n  shop: [\n    1,\n    2,\n  ],\n}",
        "{blog: {dir: \"/srv/blog\", host: \"blog.example.com\"}, shop: [1, 2]}",
    );
    // An interpolation's expression is parsed in a `"…"`, a backtick string, a `$`
    // line and a `$` value alike.
    let src = "p :: proc() {\n  a := \"x #{m[k] ?? 1}\"\n  b := `\n    日本 #{f(y)}\n    `\n  $ echo #{-n}\n  c := $ echo #{g(\"本番\") ?? z} }\n}\n";
    let parsed = parse(src, support::agents());
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("p is a declaration")
    };
    let DeclValue::Proc(proc) = &decl.value else {
        panic!("p is a proc")
    };
    let interps: Vec<&str> = interpolations(&proc.body)
        .into_iter()
        .map(|e| &src[e.span.start..e.span.end])
        .collect();
    assert_eq!(interps, ["m[k] ?? 1", "f(y)", "-n", "g(\"本番\") ?? z"]);
}

/// The expression of every `#{…}` in the block's string-like literals.
fn interpolations(block: &Block) -> Vec<&Expr> {
    let mut out = Vec::new();
    for stmt in &block.stmts {
        let lit = match &stmt.kind {
            StmtKind::Let { value, .. } => match &value.kind {
                ExprKind::Str(lit) => lit,
                ExprKind::Shell(line) => &line.command,
                _ => continue,
            },
            StmtKind::Shell(line) => &line.command,
            _ => continue,
        };
        for part in &lit.parts {
            if let StrPart::Interp(expr) = part {
                out.push(expr);
            }
        }
    }
    out
}

#[test]
fn every_node_keeps_its_span() {
    let src = r#"import "@test/kanban" as board
retry :: proc(cmd: str, ~pause: duration = 5s) -> bool {
  r := probe("cargo test #{cmd}", timeout=10m)
  n := r.log |> str.trim |> split("名前")
  return r.passed || r.log == "名前 🦀"
}
develop :: service(kanban) {
  every 1m~3m
  env { GH_TOKEN: GH_TOKEN }
}
"#;
    let parsed = parse(src, support::agents());
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let text = |span: Span| &src[span.start..span.end];
    let file = &parsed.file;
    assert_eq!(text(file.span), src);
    assert_eq!(
        text(file.imports[0].span),
        "import \"@test/kanban\" as board"
    );
    assert_eq!(text(file.imports[0].path_span), "\"@test/kanban\"");

    let Item::Decl(retry) = &file.items[0] else {
        panic!("retry is a declaration")
    };
    assert!(text(retry.span).starts_with("retry :: proc(cmd"));
    assert!(text(retry.span).ends_with("== \"名前 🦀\"\n}"));
    let DeclValue::Proc(proc) = &retry.value else {
        panic!("retry is a proc")
    };
    assert_eq!(text(proc.params[1].span), "~pause: duration = 5s");
    assert_eq!(text(proc.params[1].ty.as_ref().unwrap().span), "duration");
    assert_eq!(text(proc.rets[0].span), "bool");
    let stmts = &proc.body.stmts;
    assert_eq!(
        text(stmts[0].span),
        "r := probe(\"cargo test #{cmd}\", timeout=10m)"
    );
    let StmtKind::Let { value, .. } = &stmts[0].kind else {
        panic!("a `:=`")
    };
    let ExprKind::Call { args, .. } = &value.kind else {
        panic!("a call")
    };
    assert_eq!(text(args[1].span), "timeout=10m");
    let ExprKind::Str(lit) = &args[0].value.kind else {
        panic!("a string")
    };
    let StrPart::Interp(interp) = &lit.parts[1] else {
        panic!("an interpolation")
    };
    assert_eq!(text(interp.span), "cmd");
    // A pipe's call spans it whole, and its piped first argument holds the `|>`.
    let StmtKind::Let { value, .. } = &stmts[1].kind else {
        panic!("a `:=`")
    };
    assert_eq!(text(value.span), "r.log |> str.trim |> split(\"名前\")");
    let ExprKind::Call { callee, args } = &value.kind else {
        panic!("a call")
    };
    assert_eq!(text(callee.span), "split");
    assert_eq!(text(args[0].span), "r.log |> str.trim");
    assert_eq!(args[0].pipe.map(text), Some("|>"));
    assert_eq!(args[0].pipe.map(|pipe| pipe.start), src.rfind("|>"));
    assert_eq!(args[1].pipe, None);
    let ExprKind::Call { args, .. } = &args[0].value.kind else {
        panic!("a call")
    };
    assert_eq!(text(args[0].span), "r.log");
    assert_eq!(args[0].pipe.map(|pipe| pipe.start), src.find("|>"));
    let StmtKind::Return(values) = &stmts[2].kind else {
        panic!("a return")
    };
    let [ret] = values.as_slice() else {
        panic!("a return")
    };
    assert_eq!(text(ret.span), "r.passed || r.log == \"名前 🦀\"");
    let ExprKind::Binary { op_span, rhs, .. } = &ret.kind else {
        panic!("a binary")
    };
    assert_eq!(text(*op_span), "||");
    assert_eq!(text(rhs.span), "r.log == \"名前 🦀\"");

    let Item::Decl(develop) = &file.items[1] else {
        panic!("develop is a declaration")
    };
    let DeclValue::Def(def) = &develop.value else {
        panic!("develop is a definition")
    };
    assert_eq!(text(def.kind_span), "service");
    assert!(text(def.span).starts_with("service(kanban) {"));
    let body = def.body.as_ref().unwrap();
    assert_eq!(text(body.settings[0].span), "every 1m~3m");
    assert_eq!(text(body.settings[0].value.span()), "1m~3m");
    let SettingValue::Expr(env) = &body.settings[1].value else {
        panic!("a map")
    };
    let ExprKind::Map(entries) = &env.kind else {
        panic!("a map")
    };
    assert_eq!(text(entries[0].span), "GH_TOKEN: GH_TOKEN");
    assert_eq!(text(entries[0].key.span), "GH_TOKEN");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2048))]

    /// Over a soup of the language's keywords, punctuation, brackets, newlines, comments and
    /// multi-byte text, parsing never panics, every diagnostic renders, every span lies
    /// on character boundaries inside the file, and every comment is in the tree once.
    #[test]
    fn any_input_parses_without_panicking(
        pieces in proptest::collection::vec(
            prop_oneof![
                Just("package"), Just("x"), Just("名前"), Just(" "), Just("\n"),
                Just("::"), Just(":="), Just("="), Just("+="), Just("<-"), Just("->"),
                Just("("), Just(")"), Just("["), Just("]"), Just("{"), Just("}"),
                Just(","), Just(";"), Just(":"), Just("."), Just("~"), Just("|"), Just("|>"),
                Just("<"), Just("=="), Just("&&"), Just("??"), Just("-"), Just("!"),
                Just("..<"), Just("1"), Just("5m"), Just("\"s #{x}\""), Just("\"#{"),
                Just("`\n  t\n  `\n"), Just("$ echo\n"), Just("if"), Just("else"),
                Just("for"), Just("in"), Just("to"), Just("proc"), Just("parallel"),
                Just("with"), Just("return"), Just("fail"), Just("import"),
                Just("agent"), Just("service"), Just("queue"), Just("daemon"),
                Just("max"), Just("list"), Just("// c é\n"), Just("/* c */"),
                Just("/*\n*/"),
            ],
            0..40,
        )
    ) {
        let src: String = pieces.concat();
        let parsed = parse(&src, support::agents());
        let file = SourceFile::new(support::PATH, src.as_str());
        for diag in &parsed.diagnostics {
            prop_assert!(diag.span.end <= src.len(), "{diag:?} in {src:?}");
            prop_assert!(src.is_char_boundary(diag.span.start));
            let _ = diag.render(&file);
        }
        support::tree(&src);
        let holders = support::holders(&parsed.file);
        let attached: Vec<Span> = support::comments(&holders)
            .iter()
            .map(|a| a.comment.span)
            .collect();
        prop_assert_eq!(attached, lex(&src).comments, "in {:?}", src);
    }
}

#[test]
fn a_typed_local_names_its_type_and_its_braces_are_a_block() {
    // `IDENT :` reaching a bare `=` on its line is a typed local, so the braces around it
    // are a block; a struct literal and a map keep their meaning.
    let body = r#"reply: claude.Reply = ask coder(`
    Review the café diff — 差分を確認.
    `
)
home: str? = nil
status: afkd.Process_Result = $ git status --short
if ok { r: claude.Reply = a("go #{n}") }
for x in xs { n: list[int] = [ len(x) ] }
if r == Repo{ path: p } {
  use(r)
}
m := Repo{
  a: f(x, y=1),
  b: y,
}"#;
    assert_body(
        body,
        r#"reply: claude.Reply = (ask coder(`Review the café diff — 差分を確認.`))
home: str? = nil
status: afkd.Process_Result = $ git status --short
if ok
  r: claude.Reply = a("go #{n}")
for x in xs
  n: list[int] = [len(x)]
if (r == Repo{path: p})
  use(r)
m := Repo{a: f(x, y=1), b: y}"#,
    );
    let src = "s :: service(manual) {\n  steps { n: int = 1 }\n  env { A: f(x=1) }\n}\n";
    assert_tree(
        src,
        "s :: service(manual)\n  steps {code}\n    n: int = 1\n  env {A: f(x=1)}\n",
    );
}

#[test]
fn a_settings_list_reads_bare_as_it_reads_bracketed() {
    // §4.3: `key a, b` is the list `[ a, b ]`, in a definition's body, a nested body and
    // a one-line body alike, whatever its items are.
    let bare = r##"docs :: service(fswatch) {
  paths  "docs", "日本/設計 ノート", "#{ROOT}/README.md"
  events Create, Modify
  day    1, Last, -1, DAYS
  keys   { global { quit "q", "ctrl-c" } }
}
"##;
    let bracketed = r##"docs :: service(fswatch) {
  paths  [ "docs", "日本/設計 ノート", "#{ROOT}/README.md" ]
  events [ Create, Modify ]
  day    [ 1, Last, -1, DAYS ]
  keys   { global { quit [ "q", "ctrl-c" ] } }
}
"##;
    assert_tree(
        bare,
        r##"docs :: service(fswatch)
  paths ["docs", "日本/設計 ノート", "#{ROOT}/README.md"]
  events [Create, Modify]
  day [1, Last, (-1), DAYS]
  keys {body}
    global {body}
      quit ["q", "ctrl-c"]
"##,
    );
    assert_eq!(support::tree(bracketed), support::tree(bare));
    // The bare list spans its items, from the first to the last.
    let file = parse(bare, support::agents()).file;
    let Item::Decl(decl) = &file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Def(def) = &decl.value else {
        panic!("a definition");
    };
    let SettingValue::Expr(paths) = &def.body.as_ref().unwrap().settings[0].value else {
        panic!("a value");
    };
    assert!(matches!(paths.kind, ExprKind::List(_)));
    assert_eq!(
        &bare[paths.span.start..paths.span.end],
        r##""docs", "日本/設計 ノート", "#{ROOT}/README.md""##
    );
    // A settings file reads them the same.
    assert_eq!(
        support::settings_tree("keys {\n  global { quit \"q\", \"ctrl-c\" }\n}\n"),
        support::settings_tree("keys {\n  global { quit [ \"q\", \"ctrl-c\" ] }\n}\n")
    );
}

#[test]
fn a_line_ending_in_a_comma_carries_a_settings_list_on() {
    // Over a blank line and a comment line, one item per line, to the line that does not
    // end in `,`; the next setting is its own.
    assert_tree(
        r#"docs :: service(fswatch) {
  ignore "**/node_modules/**",

         // build output, ünïcode ✓
         "target/**",
         "*.tmp"
  debounce 500ms
  match [ ]
}
"#,
        r#"docs :: service(fswatch)
  ignore ["**/node_modules/**", "target/**", "*.tmp"]
  debounce 500ms
  match []
"#,
    );
}

#[test]
fn proc_types_and_their_optional_marks() {
    // A proc type goes wherever a type goes (§5.1). A return arrow after one belongs to
    // it, `?` binds to the nearest type, and a type in parentheses is the type itself.
    let src = r"Steps :: struct {
  run:    proc(dir: str) -> bool,
  hooks:  list[proc(name: str)],
  by_key: map[str, proc() -> int],
}

make :: proc() -> proc(x: int) -> bool {
  return lint
}

p :: proc(a: (proc() -> bool)?, b: proc() -> bool?, c: proc()?, d: proc() -> (bool)?, e: (int)) -> (proc() -> bool)? {
  f: proc(x: int) -> proc() -> bool = make
}
";
    assert_tree(
        src,
        r"Steps :: struct { run: proc(dir: str) -> bool, hooks: list[proc(name: str)], by_key: map[str, proc() -> int] }
make :: proc() -> proc(x: int) -> bool
  return lint
p :: proc(a: (proc() -> bool)?, b: proc() -> bool?, c: proc()?, d: proc() -> bool?, e: int) -> (proc() -> bool)?
  f: proc(x: int) -> proc() -> bool = make
",
    );
    // What the dump shows, by structure: which type each `?` makes optional.
    let parsed = parse(src, support::agents());
    let Item::Decl(decl) = &parsed.file.items[2] else {
        panic!("a declaration");
    };
    let DeclValue::Proc(proc) = &decl.value else {
        panic!("a proc");
    };
    let kinds: Vec<&TypeKind> = proc
        .params
        .iter()
        .map(|p| &p.ty.as_ref().expect("typed").kind)
        .collect();
    let optional_proc = |kind: &TypeKind| matches!(kind, TypeKind::Optional(inner) if matches!(inner.kind, TypeKind::Proc(_)));
    let returns_optional = |kind: &TypeKind| {
        matches!(kind, TypeKind::Proc(sig)
            if matches!(sig.rets.as_slice(), [ret] if matches!(ret.kind, TypeKind::Optional(_))))
    };
    assert!(
        optional_proc(kinds[0]),
        "(proc() -> bool)? is an optional proc"
    );
    assert!(
        returns_optional(kinds[1]),
        "proc() -> bool? returns a bool?"
    );
    assert!(optional_proc(kinds[2]), "proc()? is an optional proc");
    assert!(
        returns_optional(kinds[3]),
        "proc() -> (bool)? returns a bool?"
    );
    assert_eq!(kinds[4], &TypeKind::Int, "(int) is int");
    assert!(matches!(proc.rets.as_slice(), [ret] if optional_proc(&ret.kind)));
}

#[test]
fn brackets_after_an_agent_type_parse_as_a_type_with_types_in_brackets() {
    // The parser reads brackets after any named type as its types (§5.1), `claude.Agent`'s
    // included, which the checker refuses as an agent or session type takes none (§9.3,
    // `conformance/types/an_agent_or_session_type_takes_no_reply_type.afk`). Each type in
    // them takes a `?` of its own, and a `?` after them makes the whole type optional.
    let src = "p :: proc(a: claude.Agent[list[Bad_File]?], b: claude.Agent[list[Bad_File]]?, c: proc() -> codex.Session[int]) -> claude.Reply[Bad_File] {
}
";
    assert_tree(
        src,
        "p :: proc(a: claude.Agent[list[Bad_File]?], b: claude.Agent[list[Bad_File]]?, c: proc() -> codex.Session[int]) -> claude.Reply[Bad_File]\n",
    );
    let parsed = parse(src, support::agents());
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Proc(proc) = &decl.value else {
        panic!("a proc");
    };
    let types: Vec<_> = proc
        .params
        .iter()
        .map(|p| p.ty.as_ref().expect("typed"))
        .collect();
    let TypeKind::Applied { name, args } = &types[0].kind else {
        panic!("an applied type, not {:?}", types[0].kind);
    };
    let [inner] = args.as_slice() else {
        panic!("one type in brackets, not {args:?}");
    };
    assert_eq!(&src[name.span.start..name.span.end], "claude.Agent");
    assert!(
        matches!(inner.kind, TypeKind::Optional(_)),
        "the type in claude.Agent[list[Bad_File]?] is a list[Bad_File]?"
    );
    assert_eq!(
        &src[types[0].span.start..types[0].span.end],
        "claude.Agent[list[Bad_File]?]"
    );
    assert!(
        matches!(&types[1].kind, TypeKind::Optional(inner) if matches!(inner.kind, TypeKind::Applied { .. })),
        "claude.Agent[list[Bad_File]]? is an optional applied type"
    );
    assert!(
        matches!(&types[2].kind, TypeKind::Proc(sig)
            if matches!(sig.rets.as_slice(), [ret] if matches!(ret.kind, TypeKind::Applied { .. }))),
        "proc() -> codex.Session[int] returns an applied type"
    );
    assert!(
        matches!(proc.rets.as_slice(), [ret] if matches!(ret.kind, TypeKind::Applied { .. })),
        "the proc returns an applied type"
    );
}

#[test]
fn brackets_that_hold_no_type_after_an_agent_call_are_one_error() {
    // Brackets holding something other than a type are one error that says to drop them (an
    // agent takes no reply type, §9.3), and brackets holding nothing that parses are only the
    // parse error at that spot.
    for (value, error) in [
        (
            "claude.agent[1 + 2](model=\"sonnet — 日本 ✓\")",
            "error: the brackets after claude.agent hold its reply type",
        ),
        (
            "claude.agent[](model=\"sonnet\")",
            "error: expected an expression, found `]`",
        ),
    ] {
        let found = support::parse_diagnostics(&format!("finder :: {value}\n"));
        assert_eq!(found.matches("error:").count(), 1, "{value:?}: {found}");
        assert!(found.contains(error), "{value:?}: {found}");
    }
}

#[test]
fn a_mark_after_a_parenthesized_optional_is_eaten() {
    // `(T?)?` is `T??` (§5.1, §5.7): the extra mark is reported once
    // (`conformance/syntax/optional_marks.afk`), every mark eaten, and the type read as
    // `T?`, so the printer never meets a double optional.
    let src =
        "go :: proc(a: (proc()?)?, b: ((proc() -> bool)?)??) -> (int?)? {\n  w: (int?)? = 1\n}\n";
    assert_eq!(
        support::tree(src),
        "go :: proc(a: proc()?, b: (proc() -> bool)?) -> int?\n  w: int? = 1\n"
    );
}

#[test]
fn a_mark_after_a_return_list_belongs_to_its_last_type() {
    // Each return type takes its own `?`: `-> int, list[str]?` makes only the second one
    // optional, and a nested proc type's mark is its one type's.
    let src = "f :: proc() -> int, list[str]? {\n  return 1, nil\n}\n\nTarget :: struct {\n  on_done: proc() -> int?,\n}\n";
    assert_tree(
        src,
        "f :: proc() -> int, list[str]?\n  return 1, nil\nTarget :: struct { on_done: proc() -> int? }\n",
    );
}

#[test]
fn a_map_type_reads_its_key_then_its_value() {
    // `map[K, V]` reads its key type, then its value type, as `result[T, E]` reads its two.
    assert_tree(
        "p :: proc(m: map[Target, list[map[str, int]]], n: map[shared.Repo, str?]?) {\n}\n",
        "p :: proc(m: map[Target, list[map[str, int]]], n: map[shared.Repo, str?]?)\n",
    );
    // One type alone is one error over the whole type, read keyed by `str`, so nothing after
    // it cascades; `Map` is its own error too, as `List` is.
    let src = "p :: proc(m: map[list[int]], n: Map[Repo]) {\n  $ echo 日本 ✓\n}\n";
    let found = support::parse_diagnostics(src);
    assert_eq!(
        found
            .matches("error: a map's type names its key and its value")
            .count(),
        2,
        "{found}"
    );
    assert!(found.contains("hint: write map[str, list[int]]"), "{found}");
    assert!(found.contains("unknown type \"Map\""), "{found}");
    assert!(found.contains("hint: write map[str, Repo]"), "{found}");
    assert_eq!(
        support::tree(src),
        "p :: proc(m: map[str, list[int]], n: map[str, Repo])\n  $ echo 日本 ✓\n"
    );
    // A third type is no map's.
    let found = support::parse_diagnostics("p :: proc(m: map[str, int, bool]) {\n}\n");
    assert!(found.contains("expected `]`"), "{found}");
    // The words a type is spelled with keep their order.
    assert_eq!(
        afkd_lang::type_words(),
        ["int", "float", "bool", "str", "duration", "list", "map", "result"]
    );
}

#[test]
fn a_member_of_a_qualified_enum_before_a_block_is_a_member() {
    // `time.Weekday.Mon` ends in a type-like segment, yet the segment before it is the
    // enum's name, so the `{` after it opens the `if`'s block, not a struct literal.
    assert_body(
        "if day == time.Weekday.Mon { notify() }",
        "if (day == time.Weekday.Mon)\n  notify()",
    );
    assert_body(
        "if day == Weekday.Mon { notify() }",
        "if (day == Weekday.Mon)\n  notify()",
    );
    // A struct's own literal, one qualified by its package only, is still one.
    assert_expr(r#"shared.Repo{ path: "." }"#, r#"shared.Repo{path: "."}"#);
}

#[test]
fn struct_literals_and_the_blocks_beside_them_parse_as_before() {
    // A broken source: its tree, then its diagnostics.
    #[track_caller]
    fn assert_broken(src: &str, tree: &str, diags: &str) {
        assert_eq!(support::tree(src), tree, "for {src:?}");
        assert_eq!(support::parse_diagnostics(src), diags, "for {src:?}");
    }
    // `Name{` and `pkg.Name{` open a struct literal, with or without spaces, nested too.
    assert_tree(
        "W :: struct { a: W? }\nX :: W{a:W{a:nil}}\n",
        "W :: struct { a: W? }\nX :: W{a: W{a: nil}}\n",
    );
    assert_expr(r#"shared.Repo{ path: "." }"#, r#"shared.Repo{path: "."}"#);
    // A name, then a block on the next line: the `{` is no literal's.
    assert_broken(
        "p :: proc(ok: bool) {\n  if ok\n  {\n    $ echo hi\n  }\n}\n",
        "p :: proc(ok: bool)\n  {block}\n    $ echo hi\n",
        "kanban/kanban.afk:2:8: error: expected `{`, found a line break\n  if ok\n       ^\n",
    );
    assert_broken(
        "p :: proc(ok: bool) {\n  x := ok\n  { a: 1 }\n}\n",
        "p :: proc(ok: bool)\n  x := ok\n  {block}\n",
        "kanban/kanban.afk:3:8: error: expected a type, found `1`\n  { a: 1 }\n       ^\n",
    );
    // A typed local reaches its `=` past whole bracketed groups on its line, and no
    // further: not past a line break, an unmatched closer or an unclosed opener.
    assert_body("if ok { a: int = 1 }", "if ok\n  a: int = 1");
    assert_broken(
        "p :: proc(ok: bool) {\n  if ok { a: W{b: 1} = 2 }\n}\n",
        "p :: proc(ok: bool)\n  if ok\n",
        "kanban/kanban.afk:2:15: error: expected `=` and the local's value, found `{`\n  if ok { a: W{b: 1} = 2 }\n              ^\n  hint: a local needs a value: write `name: T = value`\n",
    );
    assert_broken(
        "p :: proc(ok: bool) {\n  if ok { a: f(x = 1) }\n}\n",
        "p :: proc(ok: bool)\n",
        "kanban/kanban.afk:2:24: error: expected `{`, found a line break\n  if ok { a: f(x = 1) }\n                       ^\n",
    );
    assert_broken(
        "p :: proc(ok: bool) {\n  if ok { a: (b = 1\n) }\n}\n",
        "p :: proc(ok: bool)\n",
        "kanban/kanban.afk:2:17: error: expected `)`, found `=`\n  if ok { a: (b = 1\n                ^\nkanban/kanban.afk:3:4: error: expected `{`, found a line break\n) }\n   ^\n",
    );
    assert_broken(
        "p :: proc(ok: bool) {\n  if ok { a: [ ) = 1 }\n}\n",
        "p :: proc(ok: bool)\n  if ok\n",
        "kanban/kanban.afk:2:14: error: expected a type, found `[`\n  if ok { a: [ ) = 1 }\n             ^\n",
    );
    assert_broken(
        "p :: proc(ok: bool) {\n  if ok { a: { = 1 }\n}\n",
        "p :: proc(ok: bool)\n",
        "kanban/kanban.afk:1:21: error: unclosed `{`\np :: proc(ok: bool) {\n                    ^\n  hint: close it with `}`\nkanban/kanban.afk:2:16: error: expected a map key, found `=`\n  if ok { a: { = 1 }\n               ^\nkanban/kanban.afk:2:21: error: missing trailing `,` in a multi-line field list\n  if ok { a: { = 1 }\n                    ^\n  hint: a field list spanning lines ends every item with `,`, the last one included\nkanban/kanban.afk:3:2: error: expected `{`, found a line break\n}\n ^\n",
    );
    // §2.6 reads a list's line breaks as the list goes, a closing fence's own excepted.
    assert_tree("Z :: f(`\n  a\n  `\n)\n", "Z :: f(`a`)\n");
    assert_broken(
        "X :: [\n  1,\n  2 ]\nY :: [ 1, ]\nZ :: f(`\n  a\n  `)\n",
        "X :: [1, 2]\nY :: [1]\nZ :: f(<error>)\n",
        "kanban/kanban.afk:3:4: error: missing trailing `,` in a multi-line list\n  2 ]\n   ^\n  hint: a list spanning lines ends every item with `,`, the last one included\nkanban/kanban.afk:4:9: error: trailing `,` in a one-line list\nY :: [ 1, ]\n        ^\n  hint: drop it; only a list spanning lines ends in `,`\nkanban/kanban.afk:5:7: error: unclosed `(`\nZ :: f(`\n      ^\n  hint: close it with `)`\nkanban/kanban.afk:5:8: error: unterminated backtick string\nZ :: f(`\n       ^\n  hint: close it with a line holding exactly 1 backtick\n",
    );
}

#[test]
fn a_bare_member_before_a_heads_block_opens_it_and_a_literal_there_stays_one() {
    // A member is written bare, a type-like name, and its `{` in the head of an `if`, a `match`,
    // a `for … in` or a `with` opens the head's block, whatever the block starts with: only
    // `name:`, a touching `{}` or fields written alone make a literal there. Inside brackets
    // the head's rule is off.
    assert_body(
        "if level == High { stop() }",
        "if (level == High)\n  stop()",
    );
    assert_body(
        "if p == Point{ x: 1 } { stop() }",
        "if (p == Point{x: 1})\n  stop()",
    );
    assert_body("if p == Point{} { stop() }", "if (p == Point{})\n  stop()");
    for src in [
        "p :: proc() {\n  if a { stop() } else if level == High {\n    io.println(\"x\")\n  }\n}\n",
        "p :: proc() {\n  match level {\n    High => stop()\n    _ => stop()\n  }\n}\n",
        "p :: proc() {\n  match High {\n    High => stop()\n    _ => stop()\n  }\n}\n",
        "p :: proc() {\n  for lvl in High {\n    io.println(lvl)\n  }\n}\n",
        "p :: proc() {\n  with High {\n    io.println(\"w\")\n  }\n}\n",
        "p :: proc() {\n  if f(Point{ x }) == High {\n    io.println(\"x\")\n  }\n}\n",
        "p :: proc() {\n  if c == Check{ name, ok, log } {\n    io.println(\"x\")\n  }\n}\n",
    ] {
        assert_eq!(support::parse_diagnostics(src), "", "for {src:?}");
    }
}

#[test]
fn a_settings_body_in_code_is_one_error_whose_hint_writes_the_literal() {
    // `src` gives exactly one error, at `at`, whose hint is ``write `hint` ``.
    #[track_caller]
    fn assert_body_error(src: &str, at: &str, hint: &str) {
        let found = support::parse_diagnostics(src);
        let head = format!(
            "kanban/kanban.afk:{at}: error: a settings body is written at the top level only\n"
        );
        assert!(found.starts_with(&head), "for {src:?}: {found}");
        assert_eq!(found.matches("error:").count(), 1, "for {src:?}: {found}");
        assert_eq!(found.matches("hint:").count(), 1, "for {src:?}: {found}");
        assert!(
            found.ends_with(&format!("  hint: write `{hint}`\n")),
            "for {src:?}: {found}"
        );
    }
    let in_proc = |stmt: &str| format!("p :: proc() {{\n  {stmt}\n}}\n");
    for (stmt, at, hint) in [
        ("x := Team{ key \"DEV\" }", "2:8", "Team{ key: \"DEV\" }"),
        (
            "x := Team{ key \"基盤\"; tier 3 }",
            "2:8",
            "Team{ key: \"基盤\", … }",
        ),
        (
            "x := Team{\n    key \"DEV\"\n    tier 3\n  }",
            "2:8",
            "Team{ key: \"DEV\", … }",
        ),
        (
            "x := shared.Team{ key \"DEV\" }",
            "2:8",
            "shared.Team{ key: \"DEV\" }",
        ),
        (
            "x := Team{ inner { depth 1 }; key \"DEV\" }",
            "2:8",
            "Team{ … }",
        ),
        ("x := Team{ labels \"a\", \"b\" }", "2:8", "Team{ … }"),
        ("x := Team{ xs [0] }", "2:8", "Team{ xs: [0] }"),
        ("x := Team{ n -1 }", "2:8", "Team{ n: -1 }"),
        ("x := Team{ f (1) }", "2:8", "Team{ f: (1) }"),
        (
            "x := Outer{ team: Team{\n    key \"DEV\"\n    tier 3\n  } }",
            "2:21",
            "Team{ key: \"DEV\", … }",
        ),
    ] {
        assert_body_error(&in_proc(stmt), at, hint);
    }
    assert_body_error(
        "X :: [ Team{ key \"DEV\" } ]\n",
        "1:8",
        "Team{ key: \"DEV\" }",
    );
    // A path, an index or a call alone in a literal is the error of a field alone, whose hint
    // names the field.
    for (stmt, shown, hint) in [
        ("x := Repo{ cfg.path }", "cfg.path", "path: cfg.path"),
        ("x := Repo{ xs[0] }", "xs[0]", "name: xs[0]"),
        ("x := Repo{ pick() }", "pick()", "name: pick()"),
    ] {
        let carets = "^".repeat(shown.len());
        assert_eq!(
            support::parse_diagnostics(&in_proc(stmt)),
            format!(
                "kanban/kanban.afk:2:14: error: a field alone takes a plain name\n  {stmt}\n             {carets}\n  hint: write {hint}\n"
            ),
            "for {stmt:?}"
        );
    }
    assert_expr("Repo{ path, branch: MASTER }", "Repo{path, branch: MASTER}");
    assert_expr("Repo{ path }", "Repo{path}");
    for src in [
        "DEV_TEAM :: Team { key \"DEV\"; tier 3 }\n",
        "DEV_TEAM :: Team{ key \"DEV\" }\n",
    ] {
        assert_eq!(support::parse_diagnostics(src), "", "for {src:?}");
    }
}

#[test]
fn a_bare_member_is_a_pattern_and_the_dotted_form_is_no_expression() {
    // A bare name or a name with places is a member's pattern, `_` is any; a member has no dotted
    // form, so `.High` is the plain error of a token that starts no expression, with no hint.
    assert_body(
        "match r {\n  Ok(v) => stop()\n  Queued => stop()\n  Failed(why, _) => stop()\n  _ => stop()\n}",
        "match r\n  Ok(v) =>\n    stop()\n  Queued =>\n    stop()\n  Failed(why, _) =>\n    stop()\n  _ =>\n    stop()",
    );
    let diagnostics = support::parse_diagnostics("X :: .High\n");
    assert!(
        diagnostics.contains("expected an expression, found `.`"),
        "{diagnostics}"
    );
    assert!(!diagnostics.contains("hint:"), "{diagnostics}");
    let diagnostics =
        support::parse_diagnostics("p :: proc() {\n  match r {\n    .Ok(v) => stop()\n  }\n}\n");
    assert!(
        diagnostics.contains("expected a pattern: Member, Member(…) or _, found `.`"),
        "{diagnostics}"
    );
}

#[test]
fn a_guard_lands_on_the_arm_it_follows() {
    // `if <condition>` between a pattern and its `=>` is the arm's guard, whatever the
    // pattern; an arm without one has none.
    assert_body(
        "match r {\n  Ok(c) if len(c) > 0 => stop()\n  Err(e) if e != \"日本\" => stop()\n  _ if ready => stop()\n  Ok(_) => stop()\n}",
        "match r\n  Ok(c) if (len(c) > 0) =>\n    stop()\n  Err(e) if (e != \"日本\") =>\n    stop()\n  _ if ready =>\n    stop()\n  Ok(_) =>\n    stop()",
    );
    let src =
        "p :: proc() {\n  match r {\n    Ok(c) if c => stop()\n    Err(_) => stop()\n  }\n}\n";
    let parsed = parse(src, support::agents());
    assert_eq!(support::parse_diagnostics(src), "");
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Proc(proc) = &decl.value else {
        panic!("a proc");
    };
    let StmtKind::Match(stmt) = &proc.body.stmts[0].kind else {
        panic!("a match statement");
    };
    let guard = stmt.arms[0].guard.as_ref().expect("the first arm's guard");
    assert_eq!(&src[guard.span.start..guard.span.end], "c");
    assert!(stmt.arms[1].guard.is_none());
}

#[test]
fn a_mut_name_is_a_pattern_that_binds_the_whole_value() {
    // `mut e` is a name the arm may change, bound to the value whole. A bare `e` reads as a
    // member's word until the resolver finds it names none, so it parses as one.
    assert_body(
        "match r {\n  Ok(v) => stop()\n  mut e => stop()\n}",
        "match r\n  Ok(v) =>\n    stop()\n  mut e =>\n    stop()",
    );
    assert_body(
        "match r {\n  Ok(v) => stop()\n  e => stop()\n}",
        "match r\n  Ok(v) =>\n    stop()\n  e =>\n    stop()",
    );
    // A `mut` before `_`, or before a member's places, binds nothing.
    for pattern in ["mut _", "mut Ok(v)"] {
        let src = format!("p :: proc() {{\n  match r {{\n    {pattern} => stop()\n  }}\n}}\n");
        let diagnostics = support::parse_diagnostics(&src);
        assert!(
            diagnostics.contains("`mut` marks only a local, an arm's binding or a parameter"),
            "for {pattern}: {diagnostics}"
        );
    }
    // A word before `(` is still a member's, and a token that is no word is no pattern.
    let diagnostics =
        support::parse_diagnostics("p :: proc() {\n  match r {\n    mut 1 => stop()\n  }\n}\n");
    assert!(
        diagnostics.contains("expected a pattern: Member, Member(…) or _, found `1`"),
        "{diagnostics}"
    );
}

#[test]
fn a_place_may_be_a_literal_of_each_kind() {
    // A string, an int, `true`, `false`, `nil`, `[ ]` and `{ }` stand where a name or `_`
    // does, beside them, in a result's pattern and a member's.
    assert_body(
        "match r {\n  Ok([ ]) => stop()\n  Ok(\"done — 完了\") => stop()\n  Ok(nil) => stop()\n  Err(e) => stop()\n}",
        "match r\n  Ok([]) =>\n    stop()\n  Ok(\"done — 完了\") =>\n    stop()\n  Ok(nil) =>\n    stop()\n  Err(e) =>\n    stop()",
    );
    assert_body(
        "match b {\n  Failed(_, 1) => stop()\n  Flagged(true, \"x\") => stop()\n  Flagged(false, nil) => stop()\n  Tagged({ }, [ ]) => stop()\n  Failed(why, _) => stop()\n}",
        "match b\n  Failed(_, 1) =>\n    stop()\n  Flagged(true, \"x\") =>\n    stop()\n  Flagged(false, nil) =>\n    stop()\n  Tagged({}, []) =>\n    stop()\n  Failed(why, _) =>\n    stop()",
    );
    for src in [
        "p :: proc() {\n  match r {\n    Ok([ ]) => return\n    Ok(w) => stop()\n    Err(_) => stop()\n  }\n}\n",
        "p :: proc() {\n  match r { Ok([ ]) => stop(); Ok(_) => stop(); Err(e) => stop() }\n}\n",
    ] {
        assert_eq!(support::parse_diagnostics(src), "", "for {src:?}");
    }
}

#[test]
fn a_place_that_is_no_literal_of_the_kinds_is_refused() {
    // A float, a duration, a negative int and a parenthesized value are no literal place;
    // the message names what a place may be.
    for place in ["1.5", "5s", "-1", "(1)"] {
        let src = format!("p :: proc() {{\n  match r {{\n    Ok({place}) => stop()\n  }}\n}}\n");
        let diagnostics = support::parse_diagnostics(&src);
        assert!(
            diagnostics.contains("expected a name to bind, _ or a literal, found"),
            "for {place}: {diagnostics}"
        );
    }
}

#[test]
fn a_list_or_map_place_with_items_and_an_interpolated_string_are_refused_with_the_hint() {
    // Only the empty list and the empty map are literal places; a string that
    // interpolates holds no fixed value. Each is the one error, with the hint.
    let one = |place: &str| {
        let src = format!("p :: proc() {{\n  match r {{\n    Ok({place}) => stop()\n  }}\n}}\n");
        support::parse_diagnostics(&src)
    };
    let diagnostics = one("[ 1 ]");
    assert!(
        diagnostics.contains("error: a list place is the empty list [ ]"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("hint: bind it and test it in the arm"),
        "{diagnostics}"
    );
    let diagnostics = one("{ a: 1 }");
    assert!(
        diagnostics.contains("error: a map place is the empty map { }"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("hint: bind it and test it in the arm"),
        "{diagnostics}"
    );
    let diagnostics = one("\"完了 #{x}\"");
    assert!(
        diagnostics.contains("error: a literal place holds no #{…}"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("hint: bind it and test it in the arm"),
        "{diagnostics}"
    );
}

#[test]
fn a_mut_before_a_literal_place_is_refused_as_one_before_a_discard_is() {
    let src =
        "p :: proc() {\n  match r {\n    Ok(mut 1) => stop()\n    Err(mut _) => stop()\n  }\n}\n";
    let diagnostics = support::parse_diagnostics(src);
    assert!(
        diagnostics.contains("hint: drop the mut: a literal binds nothing"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("hint: drop the mut: _ binds nothing"),
        "{diagnostics}"
    );
}

#[test]
fn a_list_item_that_does_not_read_breaks_a_literal_but_not_a_call_or_a_proc() {
    // A list or map literal whose item does not read is an error, not what is left of
    // it; an argument or parameter whose value or type does not read keeps its place.
    let src = "X :: [\"日本\", 1 + ]\nY :: {\"k\": [2 + ]}\nZ :: f(1 + , 2)\np :: proc(a: , b: int) -> int { return b }\n";
    assert_eq!(
        support::tree(src),
        "X :: <error>\nY :: {\"k\": <error>}\nZ :: f(<error>, 2)\np :: proc(a, b: int) -> int\n  return b\n"
    );
    // Each line is its syntax error alone.
    assert_eq!(
        support::parse_diagnostics(src),
        "kanban/kanban.afk:1:17: error: expected an expression, found `]`\nX :: [\"日本\", 1 + ]\n                  ^\nkanban/kanban.afk:2:17: error: expected an expression, found `]`\nY :: {\"k\": [2 + ]}\n                ^\nkanban/kanban.afk:3:12: error: expected an expression, found `,`\nZ :: f(1 + , 2)\n           ^\nkanban/kanban.afk:4:14: error: expected a type, found `,`\np :: proc(a: , b: int) -> int { return b }\n             ^\n"
    );
}

#[test]
fn an_arm_value_on_the_next_line_parses_as_on_the_arrows_line() {
    // The value on the line after `=>` is the arm's one statement, as on the `=>`'s line:
    // the same tree, for an `if`, a call, a literal, a block and a `$` line.
    let same = "p :: proc() {\n  match r {\n    Ok(c) => if c > 0 { go(c) } else { stop() }\n    Err(e) => fail(\"✗ #{e}\")\n    Ok(_) => \"日本\"\n    Err(_) => { go(1) }\n    _ => $ echo ü\n  }\n}\n";
    let next = "p :: proc() {\n  match r {\n    Ok(c) =>\n      if c > 0 { go(c) } else { stop() }\n    Err(e) => // why\n      fail(\"✗ #{e}\")\n    Ok(_) =>\n      \"日本\"\n    Err(_) =>\n      { go(1) }\n    _ =>\n      $ echo ü\n  }\n}\n";
    assert_eq!(support::parse_diagnostics(same), "");
    assert_eq!(support::parse_diagnostics(next), "");
    let tree = support::tree(same);
    assert!(tree.contains("Ok(c)"), "{tree}");
    assert_eq!(support::tree(next), tree);
}

#[test]
fn a_line_break_inside_a_block_comment_on_an_arm_arrow_is_not_counted() {
    // A `/* */` that spans lines ends its line where it closes, so the value after it is
    // the next line's, on the comment's last line or the one after: the tree of the arm
    // with its value on the `=>`'s line. A blank line after the comment is still one.
    let same = "p :: proc() {\n  match r {\n    Ok(c) => go(c)\n    Err(_) => \"日本\"\n  }\n}\n";
    for next in [
        "p :: proc() {\n  match r {\n    Ok(c) => /* a\n b */ go(c)\n    Err(_) => /* ü */\n      \"日本\"\n  }\n}\n",
        "p :: proc() {\n  match r {\n    Ok(c) => /* a\n b */\n      go(c)\n    Err(_) => /* ü\n */ \"日本\"\n  }\n}\n",
    ] {
        assert_eq!(support::parse_diagnostics(next), "", "{next}");
        assert_eq!(support::tree(next), support::tree(same), "{next}");
    }
    let blank = "p :: proc() {\n  match r {\n    Ok(c) => /* a\n b */\n\n    Err(_) => 0\n  }\n}\n";
    let out = support::parse_diagnostics(blank);
    assert_eq!(out.matches("error:").count(), 1, "{out}");
    assert!(out.contains("found a blank line"), "{out}");
}

#[test]
fn a_struct_field_reads_a_default_in_either_spelling() {
    let src = "Job :: struct {\n  name: str,\n  retries := 3,\n  stage: Stage = Canary,\n  after: proc() = notify_done,\n  hook: proc()?,\n}\n";
    assert_eq!(support::parse_diagnostics(src), "");
    let parsed = parse(src, support::agents());
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Struct(job) = &decl.value else {
        panic!("a struct");
    };
    let at = |span: Span| &src[span.start..span.end];
    let shape: Vec<_> = job
        .fields
        .iter()
        .map(|f| {
            (
                f.name.name.as_str(),
                f.ty.as_ref().map(|ty| at(ty.span)),
                f.default.as_ref().map(|d| at(d.span)),
                at(f.span),
                f.may_be_left_out(),
            )
        })
        .collect();
    assert_eq!(
        shape,
        [
            ("name", Some("str"), None, "name: str", false),
            ("retries", None, Some("3"), "retries := 3", true),
            (
                "stage",
                Some("Stage"),
                Some("Canary"),
                "stage: Stage = Canary",
                true
            ),
            (
                "after",
                Some("proc()"),
                Some("notify_done"),
                "after: proc() = notify_done",
                true
            ),
            ("hook", Some("proc()?"), None, "hook: proc()?", true),
        ]
    );
    assert!(matches!(
        job.fields[4].ty.as_ref().map(|ty| &ty.kind),
        Some(TypeKind::Optional(_))
    ));
}
