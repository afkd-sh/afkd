//! The parse-level errors of lang-v2 §18.2 — the "Lexical" row's separator checks
//! (a missing `;`, a missing comma, the trailing-comma rule both ways) and §6.1's
//! chained comparison — plus the parser's own recovery, each as the full §18.1 text a
//! user reads.

mod support;

use afkd_lang::ast::{DeclValue, SettingValue};
use afkd_lang::{parse, Item};

#[track_caller]
fn assert_diagnostics(src: &str, expected: &str) {
    assert_eq!(support::parse_diagnostics(src), expected, "for {src:?}");
}

/// The names the file declares at the top level, in order.
fn decl_names(src: &str) -> Vec<String> {
    parse(src)
        .file
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Decl(decl) => Some(decl.name.ident.name.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_missing_semicolon_between_two_settings_on_one_line() {
    // §2.3's own example.
    assert_diagnostics(
        "package main\nb :: agent(claude) { model \"opus\" effort high }\n",
        r##"kanban/kanban.afkd:2:35: error: missing `;` between two settings on one line
b :: agent(claude) { model "opus" effort high }
                                  ^^^^^^
  hint: separate them with `;`, or put each on its own line
"##,
    );
    assert_diagnostics(
        "package main\nb :: agent(claude) { model \"opus\"; effort high }\n",
        "",
    );
}

#[test]
fn a_missing_semicolon_between_two_statements_and_two_declarations() {
    assert_diagnostics(
        "package main\nx :: service(manual) {\n  on_run() { a() b() }\n}\n",
        r##"kanban/kanban.afkd:3:18: error: missing `;` between two statements on one line
  on_run() { a() b() }
                 ^
  hint: separate them with `;`, or put each on its own line
"##,
    );
    assert_diagnostics(
        "package main\nA :: 1 B :: 2\n",
        r##"kanban/kanban.afkd:2:8: error: missing `;` between two declarations on one line
A :: 1 B :: 2
       ^
  hint: separate them with `;`, or put each on its own line
"##,
    );
}

#[test]
fn a_missing_comma_in_a_list_a_map_arguments_and_parameters() {
    assert_diagnostics(
        "package main\nX :: [ \"Bash\" \"Edit\" ]\n",
        r##"kanban/kanban.afkd:2:15: error: missing `,` between list items
X :: [ "Bash" "Edit" ]
              ^^^^^^
  hint: separate list items with `,`
"##,
    );
    assert_diagnostics(
        "package main\nX :: { a: 1 b: 2 }\n",
        r##"kanban/kanban.afkd:2:13: error: missing `,` between map entries
X :: { a: 1 b: 2 }
            ^
  hint: separate map entries with `,`
"##,
    );
    assert_diagnostics(
        "package main\np :: proc() {\n  sh(\"x\" timeout=5m)\n}\n",
        r##"kanban/kanban.afkd:3:10: error: missing `,` between arguments
  sh("x" timeout=5m)
         ^^^^^^^
  hint: separate arguments with `,`
"##,
    );
    assert_diagnostics(
        "package main\np :: proc(a: int ~b: int) { }\n",
        r##"kanban/kanban.afkd:2:18: error: missing `,` between parameters
p :: proc(a: int ~b: int) { }
                 ^
  hint: separate parameters with `,`
"##,
    );
    // The list still holds both items, so nothing downstream cascades.
    assert_eq!(
        support::tree("package main\nX :: [ \"Bash\" \"Edit\" ]\n"),
        "package main\nX :: [\"Bash\", \"Edit\"]\n"
    );
}

#[test]
fn a_trailing_comma_on_one_line() {
    assert_diagnostics(
        "package main\nX :: [ 1, 2, ]\nY :: { a: 1, }\np :: proc() { f(1, 2,) }\n",
        r##"kanban/kanban.afkd:2:12: error: trailing `,` in a one-line list
X :: [ 1, 2, ]
           ^
  hint: drop it; only a list spanning lines ends in `,`
kanban/kanban.afkd:3:12: error: trailing `,` in a one-line map
Y :: { a: 1, }
           ^
  hint: drop it; only a map spanning lines ends in `,`
kanban/kanban.afkd:4:21: error: trailing `,` in a one-line argument list
p :: proc() { f(1, 2,) }
                    ^
  hint: drop it; only an argument list spanning lines ends in `,`
"##,
    );
}

#[test]
fn a_missing_trailing_comma_on_a_multi_line_list_map_argument_and_parameter_list() {
    let src = "package main
X :: [
  1,
  2
]
Y :: {
  a: 1
}
p :: proc(
  a: int
) {
  f(
    1
  )
}
";
    assert_diagnostics(
        src,
        r##"kanban/kanban.afkd:4:4: error: missing trailing `,` in a multi-line list
  2
   ^
  hint: a list spanning lines ends every item with `,`, the last one included
kanban/kanban.afkd:7:7: error: missing trailing `,` in a multi-line map
  a: 1
      ^
  hint: a map spanning lines ends every item with `,`, the last one included
kanban/kanban.afkd:10:9: error: missing trailing `,` in a multi-line parameter list
  a: int
        ^
  hint: a parameter list spanning lines ends every item with `,`, the last one included
kanban/kanban.afkd:13:6: error: missing trailing `,` in a multi-line argument list
    1
     ^
  hint: an argument list spanning lines ends every item with `,`, the last one included
"##,
    );
    // The same four with every trailing comma in place are clean, as are empty ones.
    let fixed = src
        .replace("  2\n", "  2,\n")
        .replace("  a: 1\n", "  a: 1,\n")
        .replace("  a: int\n", "  a: int,\n")
        .replace("    1\n", "    1,\n");
    assert_diagnostics(&fixed, "");
    assert_diagnostics("package main\nX :: [\n]\nY :: {\n}\nZ :: [ ]\n", "");
}

#[test]
fn a_line_break_inside_an_item_does_not_make_its_list_multi_line() {
    // A backtick string's lines, and the line break its closing fence ends on, are
    // the string's own; so is a nested list's.
    let src = "package main
p :: proc() {
  r := sh(`
    cargo build --release
    `
  )
  sh(`
    echo 名前 🦀
    `
  , timeout=5m)
}
X :: [ [
  1,
  2,
], 3 ]
";
    assert_diagnostics(src, "");
    // A line break between the list's own pieces does, so the last item needs a
    // comma; and only the inner list is multi-line when the outer one is not.
    assert_diagnostics(
        "package main\nX :: [\n  a,\n  b ]\nY :: [ [\n  1,\n  2 ], 3 ]\n",
        r##"kanban/kanban.afkd:4:4: error: missing trailing `,` in a multi-line list
  b ]
   ^
  hint: a list spanning lines ends every item with `,`, the last one included
kanban/kanban.afkd:7:4: error: missing trailing `,` in a multi-line list
  2 ], 3 ]
   ^
  hint: a list spanning lines ends every item with `,`, the last one included
"##,
    );
}

#[test]
fn a_chained_comparison() {
    assert_diagnostics(
        "package main\nX :: a < b < c\np :: proc() {\n  if a == b != c { }\n}\n",
        r##"kanban/kanban.afkd:2:6: error: comparisons do not chain
X :: a < b < c
     ^^^^^^^^^
  hint: join them with `&&`: `a < b && b < c`
kanban/kanban.afkd:4:6: error: comparisons do not chain
  if a == b != c { }
     ^^^^^^^^^^^
  hint: join them with `&&`: `a < b && b < c`
"##,
    );
    // One error per chain however long, and it still folds left.
    assert_eq!(
        support::parse_diagnostics("package main\nX :: a < b <= c in d\n")
            .matches("error:")
            .count(),
        1
    );
    assert_eq!(
        support::tree("package main\nX :: a < b <= c in d\n"),
        "package main\nX :: (((a < b) <= c) in d)\n"
    );
    // Joined with `&&`, or grouped, is fine.
    assert_diagnostics(
        "package main\nX :: a < b && b < c\nY :: (a == b) == c\n",
        "",
    );
}

#[test]
fn three_errors_in_three_declarations_are_all_reported() {
    let src = "package main\nX :: [ 1 2 ]\nY :: 1 2\nZ :: a < b < c\nOK :: 3\n";
    assert_diagnostics(
        src,
        r##"kanban/kanban.afkd:2:10: error: missing `,` between list items
X :: [ 1 2 ]
         ^
  hint: separate list items with `,`
kanban/kanban.afkd:3:8: error: missing `;` between two declarations on one line
Y :: 1 2
       ^
  hint: separate them with `;`, or put each on its own line
kanban/kanban.afkd:4:6: error: comparisons do not chain
Z :: a < b < c
     ^^^^^^^^^
  hint: join them with `&&`: `a < b && b < c`
"##,
    );
    // Recovery carried on past all three: the clean declaration after them is there.
    assert_eq!(decl_names(src), ["X", "Y", "Z", "OK"]);
}

#[test]
fn three_errors_in_one_proc_body_are_all_reported() {
    let src = "package main
p :: proc() {
  x := [ 1 2 ]
  a() b()
  y := a < b < c
  z()
}
q :: proc() { }
";
    assert_diagnostics(
        src,
        r##"kanban/kanban.afkd:3:12: error: missing `,` between list items
  x := [ 1 2 ]
           ^
  hint: separate list items with `,`
kanban/kanban.afkd:4:7: error: missing `;` between two statements on one line
  a() b()
      ^
  hint: separate them with `;`, or put each on its own line
kanban/kanban.afkd:5:8: error: comparisons do not chain
  y := a < b < c
       ^^^^^^^^^
  hint: join them with `&&`: `a < b && b < c`
"##,
    );
    assert_eq!(
        support::tree(src),
        "package main
p :: proc()
  x := [1, 2]
  a()
  y := ((a < b) < c)
  z()
q :: proc()
"
    );
}

#[test]
fn a_lexical_error_is_not_reported_again_by_the_parser() {
    assert_diagnostics(
        "package main\nx :: 1_ + 2\ny :: 1h30m 2\n",
        r##"kanban/kanban.afkd:2:6: error: invalid number `1_`
x :: 1_ + 2
     ^^
  hint: `_` goes between two digits, as in `1_000`
kanban/kanban.afkd:3:6: error: invalid duration `1h30m`
y :: 1h30m 2
     ^^^^^
  hint: a duration has one unit: write `90m`
kanban/kanban.afkd:3:12: error: missing `;` between two declarations on one line
y :: 1h30m 2
           ^
  hint: separate them with `;`, or put each on its own line
"##,
    );
    // An unterminated `#{` is the lexer's error alone.
    assert_diagnostics(
        "package main\nY :: \"#{a b\"\n",
        r##"kanban/kanban.afkd:2:7: error: unterminated interpolation
Y :: "#{a b"
      ^^
  hint: close it with `}` on the same line; `##{` writes a literal `#{`
"##,
    );
}

#[test]
fn a_broken_header_skips_its_whole_body() {
    // The body's lines are never read as declarations of their own.
    let src = "package main\nx :: service(y) z {\n  a b c\n  d e\n}\nok :: 1\n";
    assert_diagnostics(
        src,
        r##"kanban/kanban.afkd:2:17: error: missing `;` between two declarations on one line
x :: service(y) z {
                ^
  hint: separate them with `;`, or put each on its own line
"##,
    );
    assert_eq!(decl_names(src), ["x", "ok"]);
}

#[test]
fn an_unclosed_bracket_points_at_its_opener() {
    assert_diagnostics(
        "package main\np :: proc() {\n  if ready { }\n",
        r##"kanban/kanban.afkd:2:13: error: unclosed `{`
p :: proc() {
            ^
  hint: close it with `}`
"##,
    );
    assert_diagnostics(
        "package main\np :: proc() {\n  sh(\"make\"\n}\nq :: 1\n",
        r##"kanban/kanban.afkd:3:5: error: unclosed `(`
  sh("make"
    ^
  hint: close it with `)`
"##,
    );
    assert_diagnostics(
        "package main\n}\nx :: f())\n",
        r##"kanban/kanban.afkd:2:1: error: unmatched `}`
}
^
kanban/kanban.afkd:3:9: error: unmatched `)`
x :: f())
        ^
"##,
    );
}

#[test]
fn else_on_the_next_line_is_reported_and_kept() {
    let src = "package main
p :: proc() {
  if ready {
    go()
  }
  else {
    wait()
  }
}
";
    assert_diagnostics(
        src,
        r##"kanban/kanban.afkd:6:3: error: `else` must follow `}` on the same line
  else {
  ^^^^
  hint: write `} else {`
"##,
    );
    assert_eq!(
        support::tree(src),
        "package main\np :: proc()\n  if ready\n    go()\n  else\n    wait()\n"
    );
    assert_diagnostics(
        "package main\np :: proc() { else { } }\n",
        r##"kanban/kanban.afkd:2:15: error: `else` without `if`
p :: proc() { else { } }
              ^^^^
  hint: `else` follows an `if` block's `}` on the same line
"##,
    );
}

#[test]
fn the_package_and_import_lines() {
    assert_diagnostics(
        "x :: 1\n",
        r##"kanban/kanban.afkd:1:1: error: missing `package` line
x :: 1
^
  hint: every config file begins with `package <name>`
"##,
    );
    assert_diagnostics(
        "package apps\nimport \"shared\" as s\nimport \"@test/kanban\" as board\n",
        r##"kanban/kanban.afkd:2:17: error: a package import cannot be renamed
import "shared" as s
                ^^^^
  hint: a package keeps the name its `package` line gives it; `as` renames a plugin import, `import "@scope/name" as x`
"##,
    );
    assert_diagnostics(
        "package main\nx :: 1\nimport \"shared\"\n",
        r##"kanban/kanban.afkd:3:1: error: imports come before any declaration
import "shared"
^^^^^^
  hint: move it up, under the `package` line
"##,
    );
    assert_diagnostics(
        "package main\nimport \"#{name}\"\n",
        r##"kanban/kanban.afkd:2:8: error: an import path is a plain string
import "#{name}"
       ^^^^^^^^^
  hint: an import names a package or plugin; it cannot interpolate
"##,
    );
    // The late import is still recorded.
    assert_eq!(
        parse("package main\nx :: 1\nimport \"shared\"\n")
            .file
            .imports
            .len(),
        1
    );
}

#[test]
fn signatures_and_types() {
    assert_diagnostics(
        "package main\np :: proc(a, b: int) { }\n",
        r##"kanban/kanban.afkd:2:11: error: parameter `a` needs a type or a default
p :: proc(a, b: int) { }
          ^
  hint: write `a: T`, `a := default` or `a: T = default`
"##,
    );
    assert_diagnostics(
        "package main\np :: proc(a: float) { }\n",
        r##"kanban/kanban.afkd:2:14: error: unknown type `float`
p :: proc(a: float) { }
             ^^^^^
  hint: the types are `int`, `bool`, `string`, `duration`, `list[T]`, `map[T]`, a choice such as `"a" | "b"`, and qualified types: afkd types such as `afkd.Agent` and `afkd.Service`, and a plugin's handle types such as `kanban.Card`
"##,
    );
    assert_diagnostics(
        "package main\np :: proc() -> \"a\" | \"#{b}\" { }\n",
        r##"kanban/kanban.afkd:2:22: error: a choice is a plain string
p :: proc() -> "a" | "#{b}" { }
                     ^^^^^^
  hint: list the strings the type allows; they cannot interpolate
"##,
    );
    assert_diagnostics(
        "package main\nx :: agent { model \"opus\" }\n",
        r##"kanban/kanban.afkd:2:12: error: expected `(` and the agent kind, as in `agent(claude)`, found `{`
x :: agent { model "opus" }
           ^
"##,
    );
}

#[test]
fn statement_and_expression_forms() {
    assert_diagnostics(
        "package main\nX :: { \"#{a}\": 1 }\n",
        r##"kanban/kanban.afkd:2:8: error: a map key cannot interpolate
X :: { "#{a}": 1 }
       ^^^^^^
  hint: keys are literal; set a computed key with `m[key] = value`
"##,
    );
    assert_diagnostics(
        "package main\np :: proc() {\n  parallel(foo=1) { }\n}\n",
        r##"kanban/kanban.afkd:3:11: error: `parallel` takes only `max=N`
  parallel(foo=1) { }
          ^^^^^^^
  hint: `parallel(max=2) { ... }` runs at most two branches at once
"##,
    );
    assert_diagnostics(
        "package main\nX :: \"#{}\"\nY :: \"#{a b}\"\n",
        r##"kanban/kanban.afkd:2:7: error: empty interpolation
X :: "#{}"
      ^^^
  hint: put the value to insert between the braces: `#{name}`
kanban/kanban.afkd:3:11: error: unexpected `b` in interpolation
Y :: "#{a b}"
          ^
  hint: an interpolation holds one expression
"##,
    );
    assert_diagnostics(
        "package main\np :: proc() {\n  f() = 1\n  a.b := 1\n}\n",
        r##"kanban/kanban.afkd:3:3: error: cannot assign to this expression
  f() = 1
  ^^^
  hint: assign to a local, or into its fields and indexes: `m.k = v`, `xs[i] = v`
kanban/kanban.afkd:4:3: error: `:=` declares a plain name
  a.b := 1
  ^^^
  hint: assign into a field or index with `=`
"##,
    );
    assert_diagnostics(
        "package main\np :: proc() { fail reason }\n",
        r##"kanban/kanban.afkd:2:20: error: `fail` takes a string
p :: proc() { fail reason }
                   ^^^^^^
  hint: interpolate a value into the reason: `fail "#{reason}"`
"##,
    );
    assert_diagnostics(
        "package main\nx :: sandbox { network }\n",
        r##"kanban/kanban.afkd:2:16: error: setting `network` has no value
x :: sandbox { network }
               ^^^^^^^
  hint: write `network value` or `network { ... }`
"##,
    );
    assert_diagnostics(
        "package main\nfor a, b, c in xs { }\n",
        r##"kanban/kanban.afkd:2:11: error: a `for` binds one or two names
for a, b, c in xs { }
          ^
  hint: `for v in xs` binds each item; `for i, v in xs` puts the index or key first
"##,
    );
}

#[test]
fn a_range_or_jitter_operator_out_of_place() {
    assert_diagnostics(
        "package main\nx :: 0..<3\ny :: 1m to 2m\n",
        r##"kanban/kanban.afkd:2:7: error: unexpected `..<`
x :: 0..<3
      ^^^
  hint: `..<` makes a range only in a `for` head: `for i in 0..<n`
kanban/kanban.afkd:3:9: error: unexpected `to`
y :: 1m to 2m
        ^^
  hint: `to` makes a jitter range only as a setting's value: `poll_interval 1m to 3m`
"##,
    );
}

/// Parses `src` on a thread with the default 2 MiB stack, so a test pins that the
/// nesting cap keeps the parser inside it.
fn parse_on_a_default_thread(src: String) -> String {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || support::parse_diagnostics(&src))
        .expect("spawn the parsing thread")
        .join()
        .expect("the parser stayed inside its stack")
}

#[test]
fn nesting_too_deep_is_one_error_not_a_stack_overflow() {
    let n = 200;
    let cases = [
        format!("package main\nX :: {}1{}\n", "(".repeat(n), ")".repeat(n)),
        format!(
            "package main\nX :: {}1{}\n",
            "{a: ".repeat(n),
            "}".repeat(n)
        ),
        format!("package main\nX :: {}{}\n", "[".repeat(n), "]".repeat(n)),
        format!("package main\nX :: {}1\n", "-".repeat(n)),
        format!("package main\nX :: 1{}\n", " + 1".repeat(n)),
        format!("package main\nX :: a{}\n", ".b".repeat(n)),
        format!(
            "package main\nx :: sandbox {{\n  {}\n}}\n",
            "a { ".repeat(n) + &"}".repeat(n)
        ),
        format!(
            "package main\n{}\n",
            "for a in b { ".repeat(n) + "x[a] :: 1" + &" }".repeat(n)
        ),
        format!(
            "package main\np :: proc() {{\n  if a {{ }}{}\n}}\n",
            " else if a { }".repeat(n)
        ),
        format!(
            "package main\np :: proc(a: {}int{}) {{ }}\n",
            "list[".repeat(n),
            "]".repeat(n)
        ),
    ];
    for src in cases {
        let rendered = parse_on_a_default_thread(src.clone() + "ok :: 1\n");
        let head: String = src.chars().take(40).collect();
        assert_eq!(
            rendered.matches("error:").count(),
            1,
            "for {head:?}:\n{rendered}"
        );
        assert!(
            rendered.contains("error: nesting too deep"),
            "for {head:?}:\n{rendered}"
        );
        // The declaration after it still parses.
        assert_eq!(decl_names(&(src + "ok :: 1\n")).last().unwrap(), "ok");
    }
    // At the cap itself, it parses.
    let at_cap = format!(
        "package main\nX :: {}1{}\n",
        "(".repeat(120),
        ")".repeat(120)
    );
    assert_eq!(parse_on_a_default_thread(at_cap), "");
}

#[test]
fn a_slot_parameter_list_follows_the_comma_rules_and_closes() {
    // §2.6's comma rules, as for a proc's parameters.
    assert_diagnostics(
        "package main\nx :: service(kanban) {\n  on_claim(run card) { }\n}\n",
        r##"kanban/kanban.afkd:3:16: error: missing `,` between parameters
  on_claim(run card) { }
               ^^^^
  hint: separate parameters with `,`
"##,
    );
    assert_diagnostics(
        "package main\nx :: service(kanban) {\n  on_done(run, card, ) { }\n}\n",
        r##"kanban/kanban.afkd:3:20: error: trailing `,` in a one-line parameter list
  on_done(run, card, ) { }
                   ^
  hint: drop it; only a parameter list spanning lines ends in `,`
"##,
    );
    assert_diagnostics(
        "package main\nx :: service(fswatch) {\n  on_run(\n    run,\n    changes: list[string]\n  ) { }\n}\n",
        r##"kanban/kanban.afkd:5:26: error: missing trailing `,` in a multi-line parameter list
    changes: list[string]
                         ^
  hint: a parameter list spanning lines ends every item with `,`, the last one included
"##,
    );
    // A list missing its `)` ends at the `{`, and the block is still read.
    let unclosed = "package main\nx :: service(daily) {\n  at [ \"09:00\" ]\n  on_run(run {\n    task(run)\n  }\n}\n";
    let Item::Decl(decl) = &parse(unclosed).file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Def(def) = &decl.value else {
        panic!("a definition");
    };
    let SettingValue::Slot(slot) = &def.body.as_ref().unwrap().settings[1].value else {
        panic!("a slot");
    };
    assert_eq!((slot.params.len(), slot.body.stmts.len()), (1, 1));
    assert_diagnostics(
        unclosed,
        r##"kanban/kanban.afkd:4:9: error: unclosed `(`
  on_run(run {
        ^
  hint: close it with `)`
"##,
    );
    assert_diagnostics(
        "package main\nx :: service(daily) {\n  on_run(run: float) { }\n}\n",
        r##"kanban/kanban.afkd:3:15: error: unknown type `float`
  on_run(run: float) { }
              ^^^^^
  hint: the types are `int`, `bool`, `string`, `duration`, `list[T]`, `map[T]`, a choice such as `"a" | "b"`, and qualified types: afkd types such as `afkd.Agent` and `afkd.Service`, and a plugin's handle types such as `kanban.Card`
"##,
    );
}
