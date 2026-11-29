//! The parser's recovery from the parse-level errors of reference §16.3: what it still
//! reads around each one, as declaration names and syntax trees. Which source gives
//! which error, with its hint, is the conformance suite's (`conformance/syntax/`).

use afkd_lang::ast::{DeclValue, SettingValue};
use afkd_lang::{parse, parse_settings, Item, LabelKind, Lint, Severity, SourceFile};

use crate::support;

/// The names the file declares at the top level, in order.
fn decl_names(src: &str) -> Vec<String> {
    parse(src, support::agents())
        .file
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Decl(decl) => Some(decl.name.name.clone()),
            Item::Daemon(_) | Item::Test(_) => None,
        })
        .collect()
}

#[test]
fn an_interpolated_test_name_is_one_error_and_the_test_is_still_read() {
    let src = "test \"rejects #{1}\" {\n  _ = 1\n}\nOK :: 3\n";
    let rendered = support::parse_diagnostics(src);
    assert!(
        rendered.contains("error: a test's name is a plain string"),
        "{rendered}"
    );
    assert!(
        rendered.contains("hint: a test is named by its text; it cannot interpolate"),
        "{rendered}"
    );
    assert_eq!(rendered.matches("error:").count(), 1, "{rendered}");
    assert_eq!(decl_names(src), ["OK"]);
    assert_eq!(support::tree(src), "test \"\"\n  _ = 1\nOK :: 3\n");
}

#[test]
fn a_list_missing_a_comma_still_holds_both_items() {
    // So nothing downstream cascades.
    assert_eq!(
        support::tree("X :: [ \"Bash\" \"Edit\" ]\n"),
        "X :: [\"Bash\", \"Edit\"]\n"
    );
}

#[test]
fn a_chained_comparison_still_folds_left() {
    assert_eq!(
        support::tree("X :: a < b <= c in d\n"),
        "X :: (((a < b) <= c) in d)\n"
    );
}

#[test]
fn a_pipe_into_no_call_is_one_error_the_expression_folds_on() {
    // The pipe stands as one error, the `??` after it still folds onto it, and the
    // declaration after it is read.
    let src = "X :: a |> 2 ?? b\nOK :: 3\n";
    assert_eq!(support::tree(src), "X :: (<error> ?? b)\nOK :: 3\n");
    assert_eq!(decl_names(src), ["X", "OK"]);
    assert_eq!(
        support::parse_diagnostics(src).matches("error:").count(),
        1,
        "{}",
        support::parse_diagnostics(src)
    );
}

#[test]
fn recovery_carries_on_past_three_errors_in_three_declarations() {
    // The clean declaration after them is there.
    let src = "X :: [ 1 2 ]\nY :: 1 2\nZ :: a < b < c\nOK :: 3\n";
    assert_eq!(decl_names(src), ["X", "Y", "Z", "OK"]);
}

#[test]
fn recovery_keeps_every_statement_of_a_body_with_three_errors() {
    let src = "p :: proc() {
  x := [ 1 2 ]
  a() b()
  y := a < b < c
  z()
}
q :: proc() { }
";
    assert_eq!(
        support::tree(src),
        "p :: proc()
  x := [1, 2]
  a()
  y := ((a < b) < c)
  z()
q :: proc()
"
    );
}

#[test]
fn an_option_written_with_a_tilde_reads_as_its_hint_writes_it() {
    // A `$` line's options are a call's arguments, so `~timeout=1m` is the call's error
    // (`conformance/calls/`), and the option is read on as `timeout=1m`, nothing cascading.
    // A `$` line cannot carry a case's same-line marker, which is why this is not a case.
    let src = "p :: proc() {\n  $(~timeout=1m) make\n  $(~cwd) make\n}\n";
    let messages: Vec<(String, Vec<String>)> = parse(src, support::agents())
        .diagnostics
        .iter()
        .map(|d| {
            let labels = d.labels.iter().map(|l| l.message.clone()).collect();
            (d.message.clone(), labels)
        })
        .collect();
    assert_eq!(
        messages,
        [
            (
                "a named argument takes no ~".to_owned(),
                vec!["write timeout=1m".to_owned()]
            ),
            (
                "a named argument takes no ~".to_owned(),
                vec!["write cwd=cwd".to_owned()]
            ),
        ]
    );
    assert_eq!(
        support::tree(src),
        "p :: proc()\n  $(timeout=1m) make\n  $(cwd=cwd) make\n"
    );
}

#[test]
fn a_broken_header_skips_its_whole_body() {
    // The body's lines are never read as declarations of their own.
    let src = "x :: service(y) z {\n  a b c\n  d e\n}\nok :: 1\n";
    assert_eq!(decl_names(src), ["x", "ok"]);
}

#[test]
fn else_on_the_next_line_is_kept() {
    let src = "p :: proc() {
  if ready {
    go()
  }
  else {
    wait()
  }
}
";
    assert_eq!(
        support::tree(src),
        "p :: proc()\n  if ready\n    go()\n  else\n    wait()\n"
    );
}

#[test]
fn a_package_line_goes_and_a_late_import_is_recorded() {
    // A `;` ends the line's `package` part; what follows it is the file's next line.
    assert_eq!(decl_names("package main; x :: 1\n"), ["x"]);
    assert_eq!(
        parse("x :: 1\nimport \"shared\"\n", support::agents())
            .file
            .imports
            .len(),
        1
    );
}

#[test]
fn a_package_line_in_any_line_position_leaves_the_rest_parsed() {
    // A statement line: the statement after it still parses.
    let src = "p :: proc() {\n  package main\n  x := 1\n}\n";
    assert_eq!(support::tree(src), "p :: proc()\n  x := 1\n");

    // A definition body's setting line.
    let src = "s :: service(manual) {\n  package main\n  on_run proc(run: afkd.Run) { }\n}\n";
    let Item::Decl(decl) = &parse(src, support::agents()).file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Def(def) = &decl.value else {
        panic!("a definition");
    };
    let settings = &def.body.as_ref().unwrap().settings;
    assert_eq!(settings.len(), 1);
    assert_eq!(settings[0].key.name, "on_run");

    // The first line of a nested body: the entry after it makes the braces a body, not a
    // block whose settings would each be a broken statement.
    let src = "x :: jail {\n  fs {\n    package main\n    read [ \"/x\" ]\n  }\n}\n";
    let Item::Decl(decl) = &parse(src, support::agents()).file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Def(def) = &decl.value else {
        panic!("a definition");
    };
    let SettingValue::Body(fs) = &def.body.as_ref().unwrap().settings[0].value else {
        panic!("`fs` is a nested body");
    };
    assert_eq!(fs.settings.len(), 1);
    assert_eq!(fs.settings[0].key.name, "read");
    // Only the line goes: the next declaration parses.
    assert_eq!(
        decl_names("s :: service(manual) {\n  package main\n}\nok :: 1\n"),
        ["s", "ok"]
    );
}

#[test]
fn a_top_level_for_is_skipped_and_the_file_goes_on() {
    // The whole `for`, its multi-line body included: nothing in it is declared.
    let src = r#"REPOS :: { blog: "/srv/blog", "日本": "/srv/日本 ✓" }

for repo, dir in REPOS {
  hooks[repo] :: service(webhook) {
    secret "s"
    on_run proc(run: afkd.Run) {
      $ echo #{dir}
    }
  }
}

ok :: 1
"#;
    assert_eq!(decl_names(src), ["REPOS", "ok"]);
    // A nested one and a range included, a `daemon` block after them still parses.
    let src = "for _ in 0..<3 { for k in KEYS { x[k] :: 1 } }\nfor name in [ \"日本 ✓\" ] { }\ndaemon { }\n";
    assert!(matches!(
        parse(src, support::agents()).file.items.as_slice(),
        [Item::Daemon(_)]
    ));
}

/// Runs `f` on a thread with the stack a config load gets, so a test pins that the
/// nesting cap keeps parsing inside it.
fn on_a_load_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(afkd_lang::parser::LOAD_STACK)
        .spawn(f)
        .expect("spawn the parsing thread")
        .join()
        .expect("the parser stayed inside its stack")
}

#[test]
fn nesting_too_deep_is_one_error_not_a_stack_overflow() {
    let n = 300;
    let cases = [
        format!("X :: {}1{}\n", "(".repeat(n), ")".repeat(n)),
        format!("X :: {}1{}\n", "{a: ".repeat(n), "}".repeat(n)),
        format!("X :: {}{}\n", "[".repeat(n), "]".repeat(n)),
        format!("X :: {}1\n", "-".repeat(n)),
        format!("X :: 1{}\n", " + 1".repeat(n)),
        format!("X :: a{}\n", ".b".repeat(n)),
        format!(
            "x :: jail {{\n  {}\n}}\n",
            "a { ".repeat(n) + &"}".repeat(n)
        ),
        format!(
            "p :: proc() {{\n  {}\n}}\n",
            "for a in b { ".repeat(n) + &"}".repeat(n)
        ),
        format!(
            "p :: proc() {{\n  if a {{ }}{}\n}}\n",
            " else if a { }".repeat(n)
        ),
        format!(
            "p :: proc(a: {}int{}) {{ }}\n",
            "list[".repeat(n),
            "]".repeat(n)
        ),
    ];
    for src in cases {
        let full = src.clone() + "ok :: 1\n";
        let rendered = on_a_load_stack(move || support::parse_diagnostics(&full));
        let head: String = src.chars().take(40).collect();
        assert_eq!(
            rendered.matches("error:").count(),
            1,
            "for {head:?}:\n{rendered}"
        );
        assert!(
            rendered.contains("error: nesting deeper than 256"),
            "for {head:?}:\n{rendered}"
        );
        // The declaration after it still parses.
        let names = on_a_load_stack(move || decl_names(&(src + "ok :: 1\n")));
        assert_eq!(names.last().unwrap(), "ok");
    }
    // At the cap itself, it parses.
    let at_cap = format!("X :: {}1{}\n", "(".repeat(255), ")".repeat(255));
    assert_eq!(
        on_a_load_stack(move || support::parse_diagnostics(&at_cap)),
        ""
    );
}

#[test]
fn an_unclosed_slot_parameter_list_ends_at_the_brace_and_its_block_is_read() {
    let unclosed =
        "x :: service(daily) {\n  at [ \"09:00\" ]\n  on_run proc(run {\n    task(run)\n  }\n}\n";
    let Item::Decl(decl) = &parse(unclosed, support::agents()).file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Def(def) = &decl.value else {
        panic!("a definition");
    };
    let SettingValue::Slot(slot) = &def.body.as_ref().unwrap().settings[1].value else {
        panic!("a slot");
    };
    assert_eq!((slot.params.len(), slot.body.stmts.len()), (1, 1));
}

#[test]
fn a_settings_file_list_ending_in_a_comma_no_item_follows() {
    // A settings file is no package tree, so its case is here: one error at the `,` at
    // the end of the file.
    let settings = "quit \"q\",\n\n";
    let file = SourceFile::new(support::PATH, settings);
    let rendered: String = parse_settings(settings, support::agents())
        .diagnostics
        .iter()
        .map(|d| d.render(&file))
        .collect();
    assert_eq!(
        rendered,
        r#"kanban/kanban.afk:1:9: error: the list after `quit` ends in `,`, but no item follows
quit "q",
        ^
  hint: a trailing `,` carries the list onto the next line: remove it, or write the next item there
"#
    );
}

#[test]
fn a_settings_list_ending_in_a_comma_keeps_its_item_and_the_settings_after_it() {
    let src = r#"w :: service(fswatch) {
  paths    "docs",
  debounce 500ms
  match    "**/*.md",
  on_run proc(run: afkd.Run, changes: list[str]) {
    $ make docs
  }
}
"#;
    assert_eq!(
        support::tree(src),
        "w :: service(fswatch)\n  paths [\"docs\"]\n  debounce 500ms\n  match [\"**/*.md\"]\n  on_run(run: afkd.Run, changes: list[str])\n    $ make docs\n"
    );
    // A next setting whose value is braced would read as a struct literal item.
    let src = "w :: service(fswatch) {\n  paths \"docs\",\n  env { FOO: \"ß 日本\" }\n  events Create, Modify\n}\n";
    assert_eq!(
        support::tree(src),
        "w :: service(fswatch)\n  paths [\"docs\"]\n  env {FOO: \"ß 日本\"}\n  events [Create, Modify]\n"
    );
}

#[test]
fn a_field_or_return_type_that_does_not_read_keeps_its_place() {
    // An `Error` stands in for the part after the name, so a literal, a struct constant or a
    // `return` is not also missing the item; a default that does not read is `<error>`.
    for (src, tree) in [
        (
            "W :: struct { a: in t, b: int }\n",
            "W :: struct { a: <error>, b: int }\n",
        ),
        (
            "W :: struct { a int, b: int }\n",
            "W :: struct { a: <error>, b: int }\n",
        ),
        (
            "W :: struct { a: int = 1 + , b: int }\n",
            "W :: struct { a: int = <error>, b: int }\n",
        ),
        (
            "X :: W{a: \"日本\" + , b: 2}\n",
            "X :: W{a: <error>, b: 2}\n",
        ),
        ("X :: W{a: 1, b 2}\n", "X :: W{a: 1, b: <error>}\n"),
        (
            "S :: struct { host: in t, port: int = 1 + , run: proc(x: int) -> in t, n: int }\n",
            "S :: struct { host: <error>, port: int = <error>, run: <error>, n: int }\n",
        ),
        (
            "f :: proc() -> (1 + , int) { return 1, 2 }\n",
            "f :: proc() -> (<error>, int)\n  return 1, 2\n",
        ),
    ] {
        assert_eq!(support::tree(src), tree, "{src}");
    }
}

/// What a diagnostic says, without where: the severity, headline, lint, and each label's
/// kind and text.
type Said = (Severity, String, Option<Lint>, Vec<(LabelKind, String)>);

/// The diagnostics of `src` loaded as `daemon.afk`, without their spans.
fn said(src: &str) -> Vec<Said> {
    let dir = support::config_dir(&[("daemon.afk", src)]);
    support::load_diagnostics(dir.path())
        .into_iter()
        .map(|d| {
            let labels = d.labels.into_iter().map(|l| (l.kind, l.message)).collect();
            (d.severity, d.message, d.lint, labels)
        })
        .collect()
}

#[test]
fn a_schema_declaration_fails_as_the_same_unknown_form_as_any_word() {
    let schema = said("Target :: schema { host: str }\n");
    let shape: Vec<Said> = said("Target :: shape { host: str }\n")
        .into_iter()
        .map(|(severity, message, lint, labels)| {
            let labels = labels
                .into_iter()
                .map(|(kind, text)| (kind, text.replace("shape", "schema")))
                .collect();
            (severity, message.replace("shape", "schema"), lint, labels)
        })
        .collect();
    assert!(
        schema.iter().any(|d| d.0 == Severity::Error),
        "`schema` loads clean: {schema:?}"
    );
    assert_eq!(schema, shape);
}
