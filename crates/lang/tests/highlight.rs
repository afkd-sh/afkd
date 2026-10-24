//! The highlighter (`afkd_lang::highlight`): the roles a page paints a source in, read from
//! the lexer. It is held to the rules one construct at a time, and to tiling any input at all.

use afkd_lang::highlight::{highlight, Role};
use proptest::prelude::*;

/// The role over `needle`'s `nth` occurrence in `src`; fails if the needle straddles two.
fn role_of(src: &str, needle: &str, nth: usize) -> Role {
    let at = src
        .match_indices(needle)
        .nth(nth)
        .unwrap_or_else(|| panic!("{needle:?} #{nth} is not in the source"))
        .0;
    let roles: Vec<Role> = highlight(src)
        .into_iter()
        .filter(|(span, _)| span.start < at + needle.len() && at < span.end)
        .filter(|(span, _)| !src[span.start..span.end].trim().is_empty())
        .map(|(_, role)| role)
        .collect();
    assert!(
        roles.windows(2).all(|pair| pair[0] == pair[1]) && !roles.is_empty(),
        "{needle:?} spans {roles:?}"
    );
    roles[0]
}

/// Asserts the pieces tile `src`: in order, none empty, from 0 to its end, each on character
/// boundaries.
fn assert_tiles(src: &str) {
    let mut end = 0;
    for (span, _) in highlight(src) {
        assert_eq!(span.start, end, "a gap or overlap at {end} in {src:?}");
        assert!(span.end > span.start, "an empty piece at {end} in {src:?}");
        assert!(src.is_char_boundary(span.start) && src.is_char_boundary(span.end));
        end = span.end;
    }
    assert_eq!(end, src.len(), "the pieces stop short of {src:?}'s end");
}

/// A realistic source with every construct the grammar paints, and the ones it trips on:
/// a shebang, a nested block comment over lines, a plugin import, a declaration of a list,
/// kinds, numbers and durations, a backtick prompt with wide glyphs and an interpolation holding a
/// string, a `$` line with an interpolation, an escape and a continuation, and keywords used
/// as words, and a schema and an instance of one.
const SOURCE: &str = r##"#!/usr/bin/env afkd
/* the nightly build — 夜間 /* nested */ still a comment
   over lines */
import "@acme/kanban" as board
import "shared/agents"

RETRIES :: 3
Build_Report :: struct { ok: bool, took: int }
hooks :: [ "lint" ]

builder :: agent(claude) {
  model "opus"
  sandbox repo_only
}

nightly :: service(kanban.board) {
  every 30m~45m
  queue heavy
  on_run(run: core.Run) {
    reply := builder <- `
      Build #{run.id} — 日本語 ✓ and say "#{fs.read_file("notes.md") ?? "none"}"
      `
    $ cargo build --release #{run.id} ##{literal} \
      && echo done
    if !reply.ok { fail("build failed: #{reply.error}") }
    daemon.set_capacity(heavy, 2)
    with sandbox(repo_only) { sh("ls") }
    for i in 0..<len(hooks) { time.sleep(1s) }
    seen := has_key({ k: 1 }, "日本") && !contains(hooks, "lint")
    x := self.name ?? "1.5"
    ratio := 0.92
    return true
  }
}

Target :: schema { host: string, on_done: proc() }
staging :: deploy.Target {
  host "staging ✓"
}
"##;

#[test]
fn every_construct_paints_in_the_grammar_s_role() {
    use Role::*;
    let mut wrong = Vec::new();
    for (needle, nth, role) in [
        ("#!/usr/bin/env afkd", 0, Aside),
        ("/* nested */", 0, Aside),
        ("   over lines */", 0, Aside),
        ("import", 0, Structure),
        ("\"@acme/kanban\"", 0, Identity),
        ("as", 0, Plain),
        ("board", 0, Plain),
        ("\"shared/agents\"", 0, String),
        ("RETRIES", 0, Identity),
        ("::", 0, Structure),
        ("3", 0, Literal),
        ("Build_Report", 0, Identity),
        ("struct", 0, Structure),
        ("bool", 0, Plain),
        ("hooks", 0, Identity),
        ("\"lint\"", 0, String),
        ("builder", 0, Identity),
        ("agent", 1, Structure),
        ("claude", 0, Identity),
        ("model", 0, Plain),
        ("\"opus\"", 0, String),
        ("sandbox", 0, Structure),
        ("nightly", 1, Identity),
        ("service", 0, Structure),
        ("kanban.board", 0, Identity),
        ("30m", 0, Literal),
        ("~", 0, Structure),
        ("45m", 0, Literal),
        ("queue", 0, Structure),
        ("on_run", 0, Plain),
        ("core", 0, Identity),
        ("Run", 0, Identity),
        (":=", 0, Operator),
        ("<-", 0, Operator),
        ("Build ", 0, String),
        ("日本語 ✓", 0, String),
        ("#{run.id}", 0, Deferred),
        ("\"notes.md\"", 0, String),
        ("\"none\"", 0, String),
        ("$", 0, Operator),
        ("cargo build --release", 0, Deferred),
        ("#{run.id}", 1, Deferred),
        ("##{", 0, String),
        ("&& echo done", 0, Deferred),
        ("if", 0, Structure),
        ("fail", 0, Identity),
        ("\"build failed: ", 0, String),
        ("#{reply.error}", 0, Deferred),
        ("daemon", 0, Identity),
        ("set_capacity", 0, Plain),
        ("heavy", 1, Plain),
        ("2", 0, Literal),
        ("with", 0, Structure),
        ("sandbox", 1, Identity),
        ("sh", 1, Identity),
        ("for", 0, Structure),
        (" in ", 0, Structure),
        ("..<", 0, Plain),
        ("len", 0, Identity),
        ("has_key", 0, Identity),
        ("contains", 0, Identity),
        ("time", 0, Identity),
        ("sleep", 0, Plain),
        ("1s", 0, Literal),
        ("self", 0, Structure),
        ("??", 1, Structure),
        ("\"1.5\"", 0, String),
        ("0.92", 0, Literal),
        ("return", 0, Structure),
        ("true", 0, Literal),
        ("Target", 0, Identity),
        ("schema", 0, Structure),
        ("proc", 0, Structure),
        ("staging", 0, Identity),
        ("deploy.Target", 0, Identity),
        ("\"staging ✓\"", 0, String),
    ] {
        let got = role_of(SOURCE, needle, nth);
        if got != role {
            wrong.push(format!("{needle:?} #{nth} is {got:?}, not {role:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_tiles(SOURCE);
}

#[test]
fn an_instance_header_names_its_schema_as_a_kind() {
    // `name :: Schema {` and `name :: pkg.Schema {` paint the schema's whole name as a
    // name, as `service(kind)` does its kind; a constant or a dotted value does not.
    let src = "local :: deploy.Target { host \"ünï ✓\" }\nstaging :: Target {\n  on_done() {\n    $ echo 日本\n  }\n}\nREPO :: shared.repo\nlater :: deploy.Target\n";
    assert_eq!(role_of(src, "local", 0), Role::Identity);
    assert_eq!(role_of(src, "deploy.Target", 0), Role::Identity);
    assert_eq!(role_of(src, "staging", 0), Role::Identity);
    assert_eq!(role_of(src, "Target", 1), Role::Identity);
    assert_eq!(role_of(src, "shared", 0), Role::Plain);
    assert_eq!(role_of(src, "deploy", 1), Role::Plain);
    assert_tiles(src);
}

#[test]
fn nil_is_a_literal_and_the_optional_mark_binds_like_coalesce() {
    let src =
        "check :: proc(path: string?) -> (int, Problem?) {\n  return 1, path ?? nil // 日本 ✓\n}\n";
    assert_eq!(role_of(src, "nil", 0), Role::Literal);
    assert_eq!(role_of(src, "?", 0), Role::Structure);
    assert_eq!(role_of(src, "?", 1), Role::Structure);
    assert_eq!(role_of(src, "??", 0), Role::Structure);
    assert_tiles(src);
}

#[test]
fn only_binding_sending_and_the_shell_mark_are_the_operator() {
    // The three marks where a value moves take the operator role; every other operator
    // stays structure, on one line each so a multi-token mark cannot hide in a neighbour.
    let src = "x :: service(manual) {\n  on_run(run: core.Run) {\n    n := 1 ?? 2 // 日本 ✓\n    a <- `\n      ship it\n    `\n    pick := sel? -> b\n    m ~ \"x\"\n    $ echo \"#{n}\"\n  }\n}\n";
    for (needle, nth, role) in [
        ("::", 0, Role::Structure),
        (":=", 0, Role::Operator),
        ("??", 0, Role::Structure),
        ("<-", 0, Role::Operator),
        (":=", 1, Role::Operator),
        ("?", 2, Role::Structure),
        ("->", 0, Role::Structure),
        ("~", 0, Role::Structure),
        ("$", 0, Role::Operator),
    ] {
        assert_eq!(role_of(src, needle, nth), role, "{needle:?} #{nth}");
    }
    assert_tiles(src);
}

#[test]
fn proc_paints_as_structure_in_every_type_position() {
    // A proc type goes wherever a type goes (§5.1): `proc` is structure in each, as it
    // is in a declaration, and the arrow binds as it does there.
    let src = "Check :: struct { run: proc(dir: string) -> bool }\n\nretry :: proc(step: proc(d: string) -> bool, hooks: list[(proc() -> bool)?]) -> proc() {\n  f: proc(x: int) = noop // 日本\n}\n";
    for nth in 0..6 {
        assert_eq!(role_of(src, "proc", nth), Role::Structure, "proc #{nth}");
    }
    for nth in 0..4 {
        assert_eq!(role_of(src, "->", nth), Role::Structure, "-> #{nth}");
    }
    assert_eq!(role_of(src, "bool", 0), role_of(src, "string", 0));
    assert_tiles(src);
}

#[test]
fn time_is_a_namespace_only_before_a_dot() {
    // `time` is a common field and local name, so like `daemon` it paints as the std
    // package only when a `.` follows it.
    let src = "wait :: proc(time: duration) {\n  time.sleep(time) // 日本\n  t := run.time\n}\n";
    assert_eq!(role_of(src, "time", 0), Role::Plain);
    assert_eq!(role_of(src, "time", 1), Role::Identity);
    assert_eq!(role_of(src, "sleep", 0), Role::Plain);
    assert_eq!(role_of(src, "time", 2), Role::Plain);
    assert_eq!(role_of(src, "time", 3), Role::Plain);
    assert_tiles(src);
}

#[test]
fn strconv_is_a_namespace_only_before_a_dot() {
    // Like `time`, `strconv` paints as the std package only when a `.` follows it.
    let src = "count :: proc(strconv: string) -> int {\n  n, _ := strconv.parse_int(strconv)\n  return n // 日本 ✓\n}\n";
    assert_eq!(role_of(src, "strconv", 0), Role::Plain);
    assert_eq!(role_of(src, "strconv", 1), Role::Identity);
    assert_eq!(role_of(src, "parse_int", 0), Role::Plain);
    assert_eq!(role_of(src, "strconv", 2), Role::Plain);
    assert_tiles(src);
}

#[test]
fn json_is_a_namespace_only_before_a_dot() {
    // Like `strconv`, `json` paints as the std package only when a `.` follows it.
    let src = "ids :: proc(json: string) -> list[string] {\n  ids, _ := json.strings(json, \"items[].id\")\n  return ids // 日本 ✓\n}\n";
    assert_eq!(role_of(src, "json", 0), Role::Plain);
    assert_eq!(role_of(src, "json", 1), Role::Identity);
    assert_eq!(role_of(src, "strings", 0), Role::Plain);
    assert_eq!(role_of(src, "json", 2), Role::Plain);
    assert_tiles(src);
}

#[test]
fn io_is_a_namespace_only_before_a_dot() {
    // Like `json`, `io` paints as the std package only when a `.` follows it.
    let src = "ask :: proc(io: string) -> string {\n  line := io.read_line(io) ?? io\n  return line // 日本 ✓\n}\n";
    assert_eq!(role_of(src, "io", 0), Role::Plain);
    assert_eq!(role_of(src, "io", 1), Role::Identity);
    assert_eq!(role_of(src, "read_line", 0), Role::Plain);
    assert_eq!(role_of(src, "io", 2), Role::Plain);
    assert_eq!(role_of(src, "io", 3), Role::Plain);
    assert_tiles(src);
}

#[test]
fn a_dollar_value_paints_as_a_dollar_line() {
    // After `:=`, `=` and `return` the `$` is the operator and the rest of the line the
    // shell's, a `//`, `}` and continuation included; the interpolation is deferred.
    let src = "f :: proc() -> core.Process_Result {\n  status := $ git status // 日本 }\n  _ = $ docker stop #{name}\n  return $ cargo test \\\n    --workspace\n}\n";
    for (needle, nth, role) in [
        ("$", 0, Role::Operator),
        (" git status // 日本 }", 0, Role::Deferred),
        (":=", 0, Role::Operator),
        ("$", 1, Role::Operator),
        ("docker stop ", 0, Role::Deferred),
        ("#{name}", 0, Role::Deferred),
        ("return", 0, Role::Structure),
        ("$", 2, Role::Operator),
        (" cargo test \\\n    --workspace", 0, Role::Deferred),
    ] {
        assert_eq!(role_of(src, needle, nth), role, "{needle:?} #{nth}");
    }
    assert_tiles(src);
}

#[test]
fn a_piece_is_cut_where_a_token_or_its_role_ends() {
    let src = "x :: \"a #{b} c\" // ✓\n";
    let pieces: Vec<(&str, Role)> = highlight(src)
        .into_iter()
        .map(|(span, role)| (&src[span.start..span.end], role))
        .collect();
    assert_eq!(
        pieces,
        [
            ("x", Role::Identity),
            (" ", Role::Plain),
            ("::", Role::Structure),
            (" ", Role::Plain),
            ("\"a ", Role::String),
            ("#{b}", Role::Deferred),
            (" c\"", Role::String),
            (" ", Role::Plain),
            ("// ✓", Role::Aside),
            ("\n", Role::Plain),
        ]
    );
    assert!(highlight("").is_empty());
    let names: Vec<&str> = Role::ALL.iter().map(|role| role.as_str()).collect();
    assert_eq!(
        names,
        [
            "aside",
            "structure",
            "identity",
            "string",
            "literal",
            "deferred",
            "operator",
            "plain"
        ]
    );
}

#[test]
fn broken_source_still_tiles() {
    for src in [
        "x :: \"unterminated\n",
        "/* never closed\n  still open",
        "y := `\n  a fence that never closes\n",
        "$\n",
        "  $ echo #{unclosed\n",
        "1h30m 0x1f 1. 1e5 9999999999999999999999s\n",
        "a\r\nb :: \"c\"\r\n",
        "#!only a shebang",
        "名前 :: 🦀\n",
        "service(",
        "x[ :: 1\n",
    ] {
        assert_tiles(src);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2048))]

    /// Over a soup of the characters every construct turns on, the pieces tile the input.
    #[test]
    fn any_input_tiles(
        src in "[a-zA-Z0-9 \t\r\n\"\\\\#{}()\\[\\]$`/*!<>:=.~|&?+;,é名🦀_-]{0,64}"
    ) {
        assert_tiles(&src);
    }

    /// And over source built from the language's own words.
    #[test]
    fn any_word_soup_tiles(
        words in prop::collection::vec(
            prop::sample::select(vec![
                "service", "agent", "(", ")", "::", "import", "\"@a/b\"", "daemon", ".",
                "sandbox", "x", "Ab_Cd", "AB_1", "\n", " ", "`", "$ ", "#{", "}", "\"", "//",
                "/*", "*/", "[", "]", "1s", "2.5", "true", "self",
            ]),
            0..40,
        )
    ) {
        assert_tiles(&words.concat());
    }
}

#[test]
fn a_compound_duration_is_one_literal() {
    // One piece over the whole literal, as the grammar paints it: not a number then a word.
    let src = "brownout :: service(interval) {\n  every 4m30s~7m // 日本\n  timeout 2d12h\n}\nX :: 1h30m + 1s500ms\n";
    let pieces = highlight(src);
    for literal in ["4m30s", "2d12h", "1h30m", "1s500ms"] {
        let at = src.find(literal).expect("the literal is in the source");
        assert!(
            pieces.iter().any(|(span, role)| {
                *role == Role::Literal && span.start == at && span.end == at + literal.len()
            }),
            "{literal} is not one literal piece: {pieces:?}"
        );
    }
    assert_tiles(src);
}
