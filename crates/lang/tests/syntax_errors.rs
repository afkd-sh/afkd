//! The parse-level errors of lang-v2 §18.2 — the "Lexical" row's separator checks
//! (a missing `;`, a missing comma, the trailing-comma rule both ways) and §6.1's
//! chained comparison — plus the parser's own recovery, each as the full §18.1 text a
//! user reads.

mod support;

use afkd_lang::ast::{DeclValue, SettingValue};
use afkd_lang::{parse, parse_settings, Item, SourceFile};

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
            Item::Decl(decl) => Some(decl.name.name.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_missing_semicolon_between_two_settings_on_one_line() {
    // §2.3's own example.
    assert_diagnostics(
        "b :: agent(claude) { model \"opus\" effort high }\n",
        r##"kanban/kanban.afkd:1:35: error: missing `;` between two settings on one line
b :: agent(claude) { model "opus" effort high }
                                  ^^^^^^
  hint: separate them with `;`, or put each on its own line
"##,
    );
    assert_diagnostics("b :: agent(claude) { model \"opus\"; effort high }\n", "");
}

#[test]
fn a_missing_semicolon_between_two_statements_and_two_declarations() {
    assert_diagnostics(
        "x :: service(manual) {\n  on_run(run: core.Run) { a() b() }\n}\n",
        r##"kanban/kanban.afkd:2:31: error: missing `;` between two statements on one line
  on_run(run: core.Run) { a() b() }
                              ^
  hint: separate them with `;`, or put each on its own line
"##,
    );
    assert_diagnostics(
        "A :: 1 B :: 2\n",
        r##"kanban/kanban.afkd:1:8: error: missing `;` between two declarations on one line
A :: 1 B :: 2
       ^
  hint: separate them with `;`, or put each on its own line
"##,
    );
}

#[test]
fn a_missing_comma_in_a_list_a_map_arguments_and_parameters() {
    assert_diagnostics(
        "X :: [ \"Bash\" \"Edit\" ]\n",
        r##"kanban/kanban.afkd:1:15: error: missing `,` between list items
X :: [ "Bash" "Edit" ]
              ^^^^^^
  hint: separate list items with `,`
"##,
    );
    assert_diagnostics(
        "X :: { a: 1 b: 2 }\n",
        r##"kanban/kanban.afkd:1:13: error: missing `,` between map entries
X :: { a: 1 b: 2 }
            ^
  hint: separate map entries with `,`
"##,
    );
    assert_diagnostics(
        "p :: proc() {\n  sh(\"x\" timeout=5m)\n}\n",
        r##"kanban/kanban.afkd:2:10: error: missing `,` between arguments
  sh("x" timeout=5m)
         ^^^^^^^
  hint: separate arguments with `,`
"##,
    );
    assert_diagnostics(
        "p :: proc(a: int ~b: int) { }\n",
        r##"kanban/kanban.afkd:1:18: error: missing `,` between parameters
p :: proc(a: int ~b: int) { }
                 ^
  hint: separate parameters with `,`
"##,
    );
    // The list still holds both items, so nothing downstream cascades.
    assert_eq!(
        support::tree("X :: [ \"Bash\" \"Edit\" ]\n"),
        "X :: [\"Bash\", \"Edit\"]\n"
    );
}

#[test]
fn a_trailing_comma_on_one_line() {
    assert_diagnostics(
        "X :: [ 1, 2, ]\nY :: { a: 1, }\np :: proc() { f(1, 2,) }\n",
        r##"kanban/kanban.afkd:1:12: error: trailing `,` in a one-line list
X :: [ 1, 2, ]
           ^
  hint: drop it; only a list spanning lines ends in `,`
kanban/kanban.afkd:2:12: error: trailing `,` in a one-line map
Y :: { a: 1, }
           ^
  hint: drop it; only a map spanning lines ends in `,`
kanban/kanban.afkd:3:21: error: trailing `,` in a one-line argument list
p :: proc() { f(1, 2,) }
                    ^
  hint: drop it; only an argument list spanning lines ends in `,`
"##,
    );
}

#[test]
fn a_missing_trailing_comma_on_a_multi_line_list_map_argument_and_parameter_list() {
    let src = "X :: [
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
        r##"kanban/kanban.afkd:3:4: error: missing trailing `,` in a multi-line list
  2
   ^
  hint: a list spanning lines ends every item with `,`, the last one included
kanban/kanban.afkd:6:7: error: missing trailing `,` in a multi-line map
  a: 1
      ^
  hint: a map spanning lines ends every item with `,`, the last one included
kanban/kanban.afkd:9:9: error: missing trailing `,` in a multi-line parameter list
  a: int
        ^
  hint: a parameter list spanning lines ends every item with `,`, the last one included
kanban/kanban.afkd:12:6: error: missing trailing `,` in a multi-line argument list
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
    assert_diagnostics("X :: [\n]\nY :: {\n}\nZ :: [ ]\n", "");
}

#[test]
fn a_line_break_inside_an_item_does_not_make_its_list_multi_line() {
    // A backtick string's lines, and the line break its closing fence ends on, are
    // the string's own; so is a nested list's.
    let src = "p :: proc() {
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
        "X :: [\n  a,\n  b ]\nY :: [ [\n  1,\n  2 ], 3 ]\n",
        r##"kanban/kanban.afkd:3:4: error: missing trailing `,` in a multi-line list
  b ]
   ^
  hint: a list spanning lines ends every item with `,`, the last one included
kanban/kanban.afkd:6:4: error: missing trailing `,` in a multi-line list
  2 ], 3 ]
   ^
  hint: a list spanning lines ends every item with `,`, the last one included
"##,
    );
}

#[test]
fn a_chained_comparison() {
    assert_diagnostics(
        "X :: a < b < c\np :: proc() {\n  if a == b != c { }\n}\n",
        r##"kanban/kanban.afkd:1:6: error: comparisons do not chain
X :: a < b < c
     ^^^^^^^^^
  hint: join them with `&&`: `a < b && b < c`
kanban/kanban.afkd:3:6: error: comparisons do not chain
  if a == b != c { }
     ^^^^^^^^^^^
  hint: join them with `&&`: `a < b && b < c`
"##,
    );
    // One error per chain however long, and it still folds left.
    assert_eq!(
        support::parse_diagnostics("X :: a < b <= c in d\n")
            .matches("error:")
            .count(),
        1
    );
    assert_eq!(
        support::tree("X :: a < b <= c in d\n"),
        "X :: (((a < b) <= c) in d)\n"
    );
    // Joined with `&&`, or grouped, is fine.
    assert_diagnostics("X :: a < b && b < c\nY :: (a == b) == c\n", "");
}

#[test]
fn three_errors_in_three_declarations_are_all_reported() {
    let src = "X :: [ 1 2 ]\nY :: 1 2\nZ :: a < b < c\nOK :: 3\n";
    assert_diagnostics(
        src,
        r##"kanban/kanban.afkd:1:10: error: missing `,` between list items
X :: [ 1 2 ]
         ^
  hint: separate list items with `,`
kanban/kanban.afkd:2:8: error: missing `;` between two declarations on one line
Y :: 1 2
       ^
  hint: separate them with `;`, or put each on its own line
kanban/kanban.afkd:3:6: error: comparisons do not chain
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
    let src = "p :: proc() {
  x := [ 1 2 ]
  a() b()
  y := a < b < c
  z()
}
q :: proc() { }
";
    assert_diagnostics(
        src,
        r##"kanban/kanban.afkd:2:12: error: missing `,` between list items
  x := [ 1 2 ]
           ^
  hint: separate list items with `,`
kanban/kanban.afkd:3:7: error: missing `;` between two statements on one line
  a() b()
      ^
  hint: separate them with `;`, or put each on its own line
kanban/kanban.afkd:4:8: error: comparisons do not chain
  y := a < b < c
       ^^^^^^^^^
  hint: join them with `&&`: `a < b && b < c`
"##,
    );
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
fn a_lexical_error_is_not_reported_again_by_the_parser() {
    assert_diagnostics(
        "x :: 1_ + 2\ny :: 30m1h 2\n",
        r##"kanban/kanban.afkd:1:6: error: invalid number `1_`
x :: 1_ + 2
     ^^
  hint: `_` goes between two digits, as in `1_000`
kanban/kanban.afkd:2:6: error: invalid duration `30m1h`
y :: 30m1h 2
     ^^^^^
  hint: a duration's units go from largest to smallest, each once: write `1h30m`
kanban/kanban.afkd:2:12: error: missing `;` between two declarations on one line
y :: 30m1h 2
           ^
  hint: separate them with `;`, or put each on its own line
"##,
    );
    // An unterminated `#{` is the lexer's error alone.
    assert_diagnostics(
        "Y :: \"#{a b\"\n",
        r##"kanban/kanban.afkd:1:7: error: unterminated interpolation
Y :: "#{a b"
      ^^
  hint: close it with `}` on the same line; `##{` writes a literal `#{`
"##,
    );
}

#[test]
fn a_broken_header_skips_its_whole_body() {
    // The body's lines are never read as declarations of their own.
    let src = "x :: service(y) z {\n  a b c\n  d e\n}\nok :: 1\n";
    assert_diagnostics(
        src,
        r##"kanban/kanban.afkd:1:17: error: missing `;` between two declarations on one line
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
        "p :: proc() {\n  if ready { }\n",
        r##"kanban/kanban.afkd:1:13: error: unclosed `{`
p :: proc() {
            ^
  hint: close it with `}`
"##,
    );
    assert_diagnostics(
        "p :: proc() {\n  sh(\"make\"\n}\nq :: 1\n",
        r##"kanban/kanban.afkd:2:5: error: unclosed `(`
  sh("make"
    ^
  hint: close it with `)`
"##,
    );
    assert_diagnostics(
        "}\nx :: f())\n",
        r##"kanban/kanban.afkd:1:1: error: unmatched `}`
}
^
  hint: nothing before it opens it: delete it, or add the `{` it closes
kanban/kanban.afkd:2:9: error: unmatched `)`
x :: f())
        ^
  hint: nothing before it opens it: delete it, or add the `(` it closes
"##,
    );
}

#[test]
fn else_on_the_next_line_is_reported_and_kept() {
    let src = "p :: proc() {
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
        r##"kanban/kanban.afkd:5:3: error: `else` must follow `}` on the same line
  else {
  ^^^^
  hint: write `} else {`
"##,
    );
    assert_eq!(
        support::tree(src),
        "p :: proc()\n  if ready\n    go()\n  else\n    wait()\n"
    );
    assert_diagnostics(
        "p :: proc() { else { } }\n",
        r##"kanban/kanban.afkd:1:15: error: `else` without `if`
p :: proc() { else { } }
              ^^^^
  hint: `else` follows an `if` block's `}` on the same line
"##,
    );
}

#[test]
fn the_package_and_import_lines() {
    // The directory names the package, so a `package` line is an error wherever it
    // stands, the only one its line gets.
    assert_diagnostics("import \"shared\"\n\nx :: 1\n", "");
    assert_diagnostics(
        "x :: 1\npackage apps\n",
        r##"kanban/kanban.afkd:2:1: error: a file's package is its directory; delete this line
package apps
^^^^^^^^^^^^
  hint: nothing follows it in the file
"##,
    );
    assert_diagnostics(
        "package apps\nx :: 1\npackage apps // again\n\n\n",
        r##"kanban/kanban.afkd:1:1: error: a file's package is its directory; delete this line
package apps
^^^^^^^^^^^^
  hint: without it, the file goes on with `x :: 1` (kanban/kanban.afkd:2)
kanban/kanban.afkd:3:1: error: a file's package is its directory; delete this line
package apps // again
^^^^^^^^^^^^
  hint: nothing follows it in the file
"##,
    );
    // Without a name after it, the keyword alone is underlined, and the whole line goes.
    assert_diagnostics(
        "package\nimport \"shared\"\n",
        r##"kanban/kanban.afkd:1:1: error: a file's package is its directory; delete this line
package
^^^^^^^
  hint: without it, the file goes on with `import "shared"` (kanban/kanban.afkd:2)
"##,
    );
    assert_diagnostics(
        "package 3 \"x\"\nx :: 1\n",
        r##"kanban/kanban.afkd:1:1: error: a file's package is its directory; delete this line
package 3 "x"
^^^^^^^
  hint: without it, the file goes on with `x :: 1` (kanban/kanban.afkd:2)
"##,
    );
    // A `;` ends the line's `package` part; what follows it is the file's next line.
    assert_diagnostics(
        "package main; x :: 1\n",
        r##"kanban/kanban.afkd:1:1: error: a file's package is its directory; delete this line
package main; x :: 1
^^^^^^^^^^^^
  hint: without it, the file goes on with `x :: 1` (kanban/kanban.afkd:1)
"##,
    );
    assert_eq!(decl_names("package main; x :: 1\n"), ["x"]);
    assert_diagnostics(
        "import \"shared\" as s\nimport \"@test/kanban\" as board\n",
        r##"kanban/kanban.afkd:1:17: error: a package import cannot be renamed
import "shared" as s
                ^^^^
  hint: a package's name is its directory's; `as` renames a plugin or std import, `import "core:fs" as std_fs`
"##,
    );
    assert_diagnostics(
        "x :: 1\nimport \"shared\"\n",
        r##"kanban/kanban.afkd:2:1: error: imports come before any declaration
import "shared"
^^^^^^
  hint: move it up, before the first declaration
"##,
    );
    assert_diagnostics(
        "import \"#{name}\"\n",
        r##"kanban/kanban.afkd:1:8: error: an import path is a plain string
import "#{name}"
       ^^^^^^^^^
  hint: an import names a package or plugin; it cannot interpolate
"##,
    );
    assert_diagnostics(
        "import \"\"\n",
        r##"kanban/kanban.afkd:1:8: error: an import path is empty
import ""
       ^^
  hint: name a directory under the config root, as in import "shared"
"##,
    );
    // The late import is still recorded.
    assert_eq!(parse("x :: 1\nimport \"shared\"\n").file.imports.len(), 1);
}

/// The one diagnostic `src` gets: the `package` line error, at `at` (`line:col`).
#[track_caller]
fn assert_package_line(src: &str, at: &str) {
    let rendered = support::parse_diagnostics(src);
    assert_eq!(
        rendered.matches("error:").count(),
        1,
        "for {src:?}:\n{rendered}"
    );
    assert!(
        rendered.starts_with(&format!(
            "kanban/kanban.afkd:{at}: error: a file's package is its directory; delete this line\n"
        )),
        "for {src:?}:\n{rendered}"
    );
}

#[test]
fn a_package_line_in_any_line_position() {
    // A statement line, and the statement after it still parses.
    let src = "p :: proc() {\n  package main\n  x := 1\n}\n";
    assert_diagnostics(
        src,
        r##"kanban/kanban.afkd:2:3: error: a file's package is its directory; delete this line
  package main
  ^^^^^^^^^^^^
  hint: without it, the file goes on with `x := 1` (kanban/kanban.afkd:3)
"##,
    );
    assert_eq!(support::tree(src), "p :: proc()\n  x := 1\n");

    // A definition body's setting line.
    let src = "s :: service(manual) {\n  package main\n  on_run(run: core.Run) { }\n}\n";
    assert_package_line(src, "2:3");
    let Item::Decl(decl) = &parse(src).file.items[0] else {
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
    let src = "x :: sandbox {\n  fs {\n    package main\n    read [ \"/x\" ]\n  }\n}\n";
    assert_diagnostics(
        src,
        r##"kanban/kanban.afkd:3:5: error: a file's package is its directory; delete this line
    package main
    ^^^^^^^^^^^^
  hint: without it, the file goes on with `read [ "/x" ]` (kanban/kanban.afkd:4)
"##,
    );
    let Item::Decl(decl) = &parse(src).file.items[0] else {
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
    // …and of a nested code block, `;`-joined lines and all.
    assert_package_line(
        "s :: service(manual) {\n  on_run(run: core.Run) {\n    package main; x := 1\n    y := x\n  }\n}\n",
        "3:5",
    );
    // Only the line goes: the next declaration parses.
    assert_eq!(
        decl_names("s :: service(manual) {\n  package main\n}\nok :: 1\n"),
        ["s", "ok"]
    );

    // Inside one bracketed expression it is no line, so the parser's own error stands.
    for src in [
        "k :: [ package ]\n",
        "s :: sandbox {\n  m {\n    package main\n    a: 1\n  }\n}\n",
    ] {
        let rendered = support::parse_diagnostics(src);
        assert!(
            rendered.contains("found `package`"),
            "for {src:?}:\n{rendered}"
        );
        assert!(
            !rendered.contains("delete this line"),
            "for {src:?}:\n{rendered}"
        );
    }
}

#[test]
fn signatures_and_types() {
    assert_diagnostics(
        "p :: proc(a, b: int) { }\n",
        r##"kanban/kanban.afkd:1:11: error: parameter `a` needs a type or a default
p :: proc(a, b: int) { }
          ^
  hint: write `a: T`, `a := default` or `a: T = default`
"##,
    );
    // A set of strings is not a type: the hint is the enum to declare, named after the
    // parameter, field or proc, each string a member spelled in lower_snake. One that
    // interpolates or spells no name is left out.
    assert_diagnostics(
        "p :: proc() -> \"a\" | \"#{b}\" { }\n",
        r##"kanban/kanban.afkd:1:16: error: a type is not a set of strings
p :: proc() -> "a" | "#{b}" { }
               ^^^^^^^^^^^^
  hint: declare an enum and name it here: `P :: enum { a }`
"##,
    );
    assert_diagnostics(
        "ship :: proc(deployTarget: \"staging\" | \"Production — 本番\" | \"qa-1\" | \"STAGING\") { }\n",
        r##"kanban/kanban.afkd:1:28: error: a type is not a set of strings
ship :: proc(deployTarget: "staging" | "Production — 本番" | "qa-1" | "STAGING") { }
                           ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: declare an enum and name it here: `Deploy_Target :: enum { staging, production, qa_1 }`
"##,
    );
    assert_diagnostics(
        "X :: struct { tags: list[\"日本\" | \"—\"] }\n",
        r##"kanban/kanban.afkd:1:26: error: a type is not a set of strings
X :: struct { tags: list["日本" | "—"] }
                         ^^^^^^^^^^^^
  hint: declare an enum and name it here: `Tags :: enum { … }`
"##,
    );
    assert_diagnostics(
        "x :: agent { model \"opus\" }\n",
        r##"kanban/kanban.afkd:1:12: error: expected `(` and the agent kind, as in `agent(claude)`, found `{`
x :: agent { model "opus" }
           ^
"##,
    );
}

#[test]
fn statement_and_expression_forms() {
    assert_diagnostics(
        "X :: { \"#{a}\": 1 }\n",
        r##"kanban/kanban.afkd:1:8: error: a map key cannot interpolate
X :: { "#{a}": 1 }
       ^^^^^^
  hint: keys are literal; set a computed key with `m[key] = value`
"##,
    );
    assert_diagnostics(
        "p :: proc() {\n  parallel(foo=1) { }\n}\n",
        r##"kanban/kanban.afkd:2:11: error: `parallel` takes only `max=N`
  parallel(foo=1) { }
          ^^^^^^^
  hint: `parallel(max=2) { ... }` runs at most two branches at once
"##,
    );
    assert_diagnostics(
        "X :: \"#{}\"\nY :: \"#{a b}\"\n",
        r##"kanban/kanban.afkd:1:7: error: empty interpolation
X :: "#{}"
      ^^^
  hint: put the value to insert between the braces: `#{name}`
kanban/kanban.afkd:2:11: error: unexpected `b` in interpolation
Y :: "#{a b}"
          ^
  hint: an interpolation holds one expression
"##,
    );
    assert_diagnostics(
        "p :: proc() {\n  f() = 1\n  a.b := 1\n}\n",
        r##"kanban/kanban.afkd:2:3: error: cannot assign to this expression
  f() = 1
  ^^^
  hint: assign to a local, or into its fields and indexes: `m.k = v`, `xs[i] = v`
kanban/kanban.afkd:3:3: error: `:=` declares a plain name
  a.b := 1
  ^^^
  hint: assign into a field or index with `=`
"##,
    );
    // Only a string or nothing after it reads as the staged keyword form (lang-v2
    // §7.10): a reason held in a name is not taken for one.
    assert_diagnostics(
        "p :: proc() { fail reason }\n",
        r##"kanban/kanban.afkd:1:20: error: missing `;` between two statements on one line
p :: proc() { fail reason }
                   ^^^^^^
  hint: separate them with `;`, or put each on its own line
"##,
    );
    assert_diagnostics(
        "x :: sandbox { network }\n",
        r##"kanban/kanban.afkd:1:16: error: setting `network` has no value
x :: sandbox { network }
               ^^^^^^^
  hint: write `network value` or `network { ... }`
"##,
    );
    assert_diagnostics(
        "p :: proc() {\n  for a, b, c in xs { }\n}\n",
        r#"kanban/kanban.afkd:2:13: error: a `for` binds one or two names
  for a, b, c in xs { }
            ^
  hint: `for v in xs` binds each item; `for i, v in xs` puts the index or key first
"#,
    );
}

#[test]
fn a_top_level_for_is_one_error_and_the_file_goes_on() {
    // The whole `for`, its multi-line body included, is skipped: nothing in it is
    // declared or reported again, and what follows it parses.
    let src = r##"REPOS :: { blog: "/srv/blog", "日本": "/srv/日本 ✓" }

for repo, dir in REPOS {
  hooks[repo] :: service(webhook) {
    secret "s"
    on_run(run: core.Run) {
      $ echo #{dir}
    }
  }
}

ok :: 1
"##;
    assert_diagnostics(
        src,
        r#"kanban/kanban.afkd:3:1: error: a `for` runs only inside a proc or a slot
for repo, dir in REPOS {
^^^
  hint: write each definition out, and put the part they repeat in a proc they call
"#,
    );
    assert_eq!(decl_names(src), ["REPOS", "ok"]);

    // One error per `for`, a nested one and a range included, and a `daemon` block after
    // them still parses.
    let src = "for _ in 0..<3 { for k in KEYS { x[k] :: 1 } }\nfor name in [ \"日本 ✓\" ] { }\ndaemon { }\n";
    assert_diagnostics(
        src,
        r#"kanban/kanban.afkd:1:1: error: a `for` runs only inside a proc or a slot
for _ in 0..<3 { for k in KEYS { x[k] :: 1 } }
^^^
  hint: write each definition out, and put the part they repeat in a proc they call
kanban/kanban.afkd:2:1: error: a `for` runs only inside a proc or a slot
for name in [ "日本 ✓" ] { }
^^^
  hint: write each definition out, and put the part they repeat in a proc they call
"#,
    );
    assert!(matches!(
        parse(src).file.items.as_slice(),
        [Item::Daemon(_)]
    ));
}

#[test]
fn a_float_without_its_whole_part() {
    assert_diagnostics(
        "x :: .5\ny :: [ 1.5, .25 ]\nz :: 2.0 * .5_0\n",
        r##"kanban/kanban.afkd:1:6: error: invalid number `.5`
x :: .5
     ^^
  hint: write `0.5`
kanban/kanban.afkd:2:13: error: invalid number `.25`
y :: [ 1.5, .25 ]
            ^^^
  hint: write `0.25`
kanban/kanban.afkd:3:12: error: invalid number `.5_0`
z :: 2.0 * .5_0
           ^^^^
  hint: write `0.5_0`
"##,
    );
    // Spaced apart, it is a stray `.`, not a number.
    assert_diagnostics(
        "x :: . 5\n",
        r##"kanban/kanban.afkd:1:6: error: expected an expression, found `.`
x :: . 5
     ^
"##,
    );
}

#[test]
fn a_range_or_jitter_operator_out_of_place() {
    assert_diagnostics(
        "x :: 0..<3\ny :: 1m~2m\n",
        r##"kanban/kanban.afkd:1:7: error: unexpected `..<`
x :: 0..<3
      ^^^
  hint: `..<` makes a range only in a `for` head: `for i in 0..<n`
kanban/kanban.afkd:2:8: error: unexpected `~`
y :: 1m~2m
       ^
  hint: `~` makes a jitter range only as a setting's value, `poll_interval 1m~3m`, or marks a named-only parameter: `proc(~at: int)`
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
        format!("X :: {}1{}\n", "(".repeat(n), ")".repeat(n)),
        format!("X :: {}1{}\n", "{a: ".repeat(n), "}".repeat(n)),
        format!("X :: {}{}\n", "[".repeat(n), "]".repeat(n)),
        format!("X :: {}1\n", "-".repeat(n)),
        format!("X :: 1{}\n", " + 1".repeat(n)),
        format!("X :: a{}\n", ".b".repeat(n)),
        format!(
            "x :: sandbox {{\n  {}\n}}\n",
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
    let at_cap = format!("X :: {}1{}\n", "(".repeat(120), ")".repeat(120));
    assert_eq!(parse_on_a_default_thread(at_cap), "");
}

#[test]
fn a_slot_parameter_list_follows_the_comma_rules_and_closes() {
    // §2.6's comma rules, as for a proc's parameters.
    assert_diagnostics(
        "x :: service(kanban) {\n  on_claim(card kanban) { }\n}\n",
        r##"kanban/kanban.afkd:2:17: error: missing `,` between parameters
  on_claim(card kanban) { }
                ^^^^^^
  hint: separate parameters with `,`
"##,
    );
    assert_diagnostics(
        "x :: service(kanban) {\n  on_done(run, card, ) { }\n}\n",
        r##"kanban/kanban.afkd:2:20: error: trailing `,` in a one-line parameter list
  on_done(run, card, ) { }
                   ^
  hint: drop it; only a parameter list spanning lines ends in `,`
"##,
    );
    assert_diagnostics(
        "x :: service(fswatch) {\n  on_run(\n    run,\n    changes: list[string]\n  ) { }\n}\n",
        r##"kanban/kanban.afkd:4:26: error: missing trailing `,` in a multi-line parameter list
    changes: list[string]
                         ^
  hint: a parameter list spanning lines ends every item with `,`, the last one included
"##,
    );
    // A list missing its `)` ends at the `{`, and the block is still read.
    let unclosed =
        "x :: service(daily) {\n  at [ \"09:00\" ]\n  on_run(run {\n    task(run)\n  }\n}\n";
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
        r##"kanban/kanban.afkd:3:9: error: unclosed `(`
  on_run(run {
        ^
  hint: close it with `)`
"##,
    );
}

#[test]
fn a_closer_inside_a_list_that_opens_nothing() {
    // The fourth `unmatched` site; a settings file's is in settings_files.rs.
    assert_diagnostics(
        "REPOS :: [\"媒体\", \"api\")]\n",
        r##"kanban/kanban.afkd:1:22: error: unmatched `)`
REPOS :: ["媒体", "api")]
                       ^
  hint: nothing before it opens it: delete it, or add the `(` it closes
"##,
    );
}

#[test]
fn a_single_pipe_is_not_logical_or() {
    // Not "missing `;`": the `|` is what is wrong, and `||` is what was meant.
    assert_diagnostics(
        "gate :: proc(a: bool, b: bool) {\n  ready := a | b\n}\n",
        r##"kanban/kanban.afkd:2:14: error: unexpected `|`
  ready := a | b
             ^
  hint: `||` is logical or
"##,
    );
}

#[test]
fn a_reserved_word_where_a_name_goes() {
    // A parameter, a field and a top-level name.
    assert_diagnostics(
        "gate :: proc(if: int) {\n}\nRepo :: struct { url: string, for: int }\nwith :: 1\n",
        r##"kanban/kanban.afkd:1:14: error: expected a parameter name, found `if`
gate :: proc(if: int) {
             ^^
  hint: `if` is a reserved word; pick another name
kanban/kanban.afkd:3:31: error: expected a field name, found `for`
Repo :: struct { url: string, for: int }
                              ^^^
  hint: `for` is a reserved word; pick another name
kanban/kanban.afkd:4:1: error: expected a declaration, found `with`
with :: 1
^^^^
  hint: `with` is a reserved word; pick another name
"##,
    );
}

#[test]
fn a_top_level_name_declared_with_eq_or_colon_eq() {
    assert_diagnostics(
        "REPO = \"/srv/媒体\"\nPROMPTS := `\n  review the diff\n  `\n",
        r##"kanban/kanban.afkd:1:6: error: expected `::` after `REPO`, found `=`
REPO = "/srv/媒体"
     ^
  hint: a top-level name is declared with `::`: REPO :: …
kanban/kanban.afkd:2:9: error: expected `::` after `PROMPTS`, found `:=`
PROMPTS := `
        ^^
  hint: a top-level name is declared with `::`: PROMPTS :: …
"##,
    );
}

#[test]
fn empty_return_parentheses_name_no_type() {
    assert_diagnostics(
        "f :: proc() -> () {\n}\n",
        r#"kanban/kanban.afkd:1:17: error: expected a return type, found `)`
f :: proc() -> () {
                ^
  hint: name the types it returns, or drop `-> ()` to return nothing
"#,
    );
}

#[test]
fn a_destructuring_declares_plain_names() {
    assert_diagnostics(
        "f :: proc() {\n  m.k, b := split(\"日本 x\")\n}\n",
        r#"kanban/kanban.afkd:2:3: error: `:=` declares a plain name
  m.k, b := split("日本 x")
  ^^^
  hint: assign into a field or index with `=`
"#,
    );
}

#[test]
fn a_destructuring_takes_only_colon_eq_or_eq() {
    assert_diagnostics(
        "f :: proc() {\n  a, b += split(\"a\")\n}\n",
        r#"kanban/kanban.afkd:2:8: error: expected `:=` or `=` after the names, found `+=`
  a, b += split("a")
       ^^
  hint: declare the names with `:=`, or assign them with `=`
"#,
    );
}

#[test]
fn a_destructuring_of_only_discards_keeps_nothing() {
    assert_diagnostics(
        "f :: proc() {\n  _, _, _ = split(\"a\")\n}\n",
        r#"kanban/kanban.afkd:2:3: error: a destructuring of only _ keeps nothing
  _, _, _ = split("a")
  ^^^^^^^
  hint: drop every value with `_ = …`
"#,
    );
}

#[test]
fn a_type_is_optional_once() {
    // `T??` lexes as `T` then `??`, and `T? ?` as two marks: each type is one error, and
    // it still reads as `T?`, so `a ?? 0` after it does not cascade.
    assert_diagnostics(
        "f :: proc(a: string??, b: list[Repo]? ?) -> int?? {\n  return a ?? 0\n}\n",
        r#"kanban/kanban.afkd:1:20: error: a type is optional once
f :: proc(a: string??, b: list[Repo]? ?) -> int?? {
                   ^^
  hint: write `string?`
kanban/kanban.afkd:1:39: error: a type is optional once
f :: proc(a: string??, b: list[Repo]? ?) -> int?? {
                                      ^
  hint: write `list[Repo]?`
kanban/kanban.afkd:1:48: error: a type is optional once
f :: proc(a: string??, b: list[Repo]? ?) -> int?? {
                                               ^^
  hint: write `int?`
"#,
    );
}

#[test]
fn a_stray_question_mark_is_one_error() {
    assert_diagnostics(
        "f :: proc(ok: bool) {\n  n := ok ? 1 : 2\n  $ echo \"日本 #{n}\"\n}\n",
        r#"kanban/kanban.afkd:2:11: error: unexpected `?`
  n := ok ? 1 : 2
          ^
  hint: `??` gives a fallback for nil; `T?` is an optional type
"#,
    );
}

#[test]
fn a_dollar_command_after_an_equals_that_takes_no_value() {
    // A struct field's default is read as an expression, not a `$` value: one error at
    // the `$`, its hint the lexer's, and nothing cascades past the struct.
    assert_diagnostics(
        "Repo :: struct {\n  path: string,\n  a: string = $ ls 日本\n}\n\nX :: 1\n",
        r#"kanban/kanban.afkd:3:15: error: expected an expression, found a `$` line
  a: string = $ ls 日本
              ^^^^^^^^^
  hint: the command runs to the end of the line, so nothing can follow it: write `r := $ …` on its own line, or call `sh(…)`
"#,
    );
    // A second `=` on a statement's line is the next statement, which the `;` rule
    // reports once; the `$` after it raises nothing more.
    assert_diagnostics(
        "f :: proc() {\n  x := y = $ ls\n}\n",
        r#"kanban/kanban.afkd:2:10: error: missing `;` between two statements on one line
  x := y = $ ls
         ^
  hint: separate them with `;`, or put each on its own line
"#,
    );
    // v1's `const` and `let` keep their own errors, the fix quoting the `$` value.
    assert_diagnostics(
        "const X = $ ls\n",
        r#"kanban/kanban.afkd:1:1: error: `const` is not a keyword
const X = $ ls
^^^^^
  hint: a constant is declared with `::`: write `X :: …`
"#,
    );
    assert_diagnostics(
        "f :: proc() {\n  let status = $ git status --porcelain\n}\n",
        r#"kanban/kanban.afkd:2:3: error: `let` is not a keyword
  let status = $ git status --porcelain
  ^^^
  hint: a local is declared with `:=`: write `status := $ git status --porcelain`
"#,
    );
}

#[test]
fn a_settings_list_ending_in_a_comma_no_item_follows() {
    // One error at the `,`, whichever way the list ends: at its body's `}`, at the end of
    // a settings file, or before the next setting or a slot, which still parse.
    assert_diagnostics(
        "w :: service(fswatch) { paths \"日本\", }\n",
        r##"kanban/kanban.afkd:1:35: error: the list after `paths` ends in `,`, but no item follows
w :: service(fswatch) { paths "日本", }
                                    ^
  hint: a trailing `,` carries the list onto the next line: remove it, or write the next item there
"##,
    );
    let settings = "quit \"q\",\n\n";
    let file = SourceFile::new(support::PATH, settings);
    let rendered: String = parse_settings(settings)
        .diagnostics
        .iter()
        .map(|d| d.render(&file))
        .collect();
    assert_eq!(
        rendered,
        r##"kanban/kanban.afkd:1:9: error: the list after `quit` ends in `,`, but no item follows
quit "q",
        ^
  hint: a trailing `,` carries the list onto the next line: remove it, or write the next item there
"##
    );
    let src = r#"w :: service(fswatch) {
  paths    "docs",
  debounce 500ms
  match    "**/*.md",
  on_run(run: core.Run, changes: list[string]) {
    $ make docs
  }
}
"#;
    assert_diagnostics(
        src,
        r##"kanban/kanban.afkd:2:18: error: the list after `paths` ends in `,`, but no item follows
  paths    "docs",
                 ^
  hint: a trailing `,` carries the list onto the next line: remove it, or write the next item there
kanban/kanban.afkd:4:21: error: the list after `match` ends in `,`, but no item follows
  match    "**/*.md",
                    ^
  hint: a trailing `,` carries the list onto the next line: remove it, or write the next item there
"##,
    );
    assert_eq!(
        support::tree(src),
        "w :: service(fswatch)\n  paths [\"docs\"]\n  debounce 500ms\n  match [\"**/*.md\"]\n  on_run(run: core.Run, changes: list[string])\n    $ make docs\n"
    );
    // A next setting whose value is braced would read as a struct literal item.
    let src = "w :: service(fswatch) {\n  paths \"docs\",\n  env { FOO: \"ß 日本\" }\n  events create, modify\n}\n";
    assert_diagnostics(
        src,
        r##"kanban/kanban.afkd:2:15: error: the list after `paths` ends in `,`, but no item follows
  paths "docs",
              ^
  hint: a trailing `,` carries the list onto the next line: remove it, or write the next item there
"##,
    );
    assert_eq!(
        support::tree(src),
        "w :: service(fswatch)\n  paths [\"docs\"]\n  env {FOO: \"ß 日本\"}\n  events [create, modify]\n"
    );
}

#[test]
fn code_and_constants_take_no_bare_list() {
    // A comma after a value is a settings line's only: elsewhere it ends nothing.
    assert_diagnostics(
        "X :: \"a\", \"b\"\n",
        r##"kanban/kanban.afkd:1:9: error: missing `;` between two declarations on one line
X :: "a", "b"
        ^
  hint: separate them with `;`, or put each on its own line
"##,
    );
    assert_diagnostics(
        "go :: proc() {\n  xs := \"a\", \"b\"\n}\n",
        r##"kanban/kanban.afkd:2:12: error: missing `;` between two statements on one line
  xs := "a", "b"
           ^
  hint: separate them with `;`, or put each on its own line
"##,
    );
}
