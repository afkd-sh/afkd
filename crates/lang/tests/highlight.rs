//! The highlighter (`afkd_lang::highlight`): the roles a page paints a source in, read from
//! the lexer. It is held to the rules one construct at a time, and to tiling any input at all.

use afkd_lang::highlight::{highlight, Role};
use afkd_lang::Span;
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
        assert!(
            src.is_char_boundary(span.start) && src.is_char_boundary(span.end),
            "a piece splits a char at {end} in {src:?}"
        );
        end = span.end;
    }
    assert_eq!(end, src.len(), "the pieces stop short of {src:?}'s end");
}

/// A realistic source with every construct the grammar paints, and the ones it trips on:
/// a shebang, a nested block comment over lines, a plugin import, a declaration of a list,
/// kinds, numbers and durations, a backtick prompt with wide glyphs and an interpolation holding a
/// string, a `$` line with a flag, an interpolation, an escape and a continuation, keywords
/// used as words, primitive types, an enum value and a range, and a struct and a constant
/// of one.
const SOURCE: &str = r##"#!/usr/bin/env afkd
/* the nightly build — 夜間 /* nested */ still a comment
   over lines */
import "@acme/kanban" as board
import "shared/agents"

RETRIES :: 3
Build_Report :: struct { ok: bool, took: int }
hooks :: [ "lint" ]

builder :: claude.agent(
  model="opus",
  jail=.repo_only,
)

nightly :: service(kanban.board) {
  every 30m~45m
  queue heavy
  on_run proc(run: afkd.Run) {
    reply := ask builder(`
      Build #{run.id} — 日本語 ✓ and say "#{ok(fs.read_file("notes.md")) ?? "none"}"
      `
    )
    $ cargo build --release #{run.id} ##{literal} \
      && echo done
    if reply.error != nil { fail("build failed: #{reply.error.message}") }
    afkd.set_capacity("heavy", 2)
    jailed repo_only { sh("ls") }
    with queue(heavy) { sh("make") }
    for i in 0..<len(hooks) { time.sleep(1s) }
    if reply.verdict == Blocked { return false }
    seen := map.has_key({ k: 1 }, "日本") && !list.contains(hooks, "lint")
    first := list.slice(list.sort(map.keys({ b: 2 })), 0, to=1)
    inspect(first)
    x := self.name ?? "1.5"
    ratio := 0.92
    return true
  }
}

Target :: struct { host: str, on_done: proc() }
STAGING :: deploy.Target {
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
        ("as", 0, Structure),
        ("board", 0, Plain),
        ("\"shared/agents\"", 0, String),
        ("RETRIES", 0, Identity),
        ("::", 0, Structure),
        ("3", 0, Literal),
        ("Build_Report", 0, Identity),
        ("struct", 0, Structure),
        ("bool", 0, Identity),
        ("int", 0, Identity),
        ("hooks", 0, Identity),
        ("\"lint\"", 0, String),
        ("builder", 0, Identity),
        ("agent", 1, Plain),
        ("claude", 0, Identity),
        ("model", 0, Plain),
        ("\"opus\"", 0, String),
        ("jail", 0, Structure),
        ("nightly", 1, Identity),
        ("service", 0, Structure),
        ("kanban.board", 0, Identity),
        ("30m", 0, Literal),
        ("~", 0, Structure),
        ("45m", 0, Literal),
        ("queue", 0, Structure),
        ("on_run", 0, Plain),
        ("afkd", 1, Identity),
        ("Run", 0, Identity),
        (":=", 0, Operator),
        ("ask", 0, Structure),
        ("Build ", 0, String),
        ("日本語 ✓", 0, String),
        ("#{run.id}", 0, Deferred),
        ("\"notes.md\"", 0, String),
        ("\"none\"", 0, String),
        ("$", 0, Operator),
        ("cargo", 0, Identity),
        (" build ", 1, Deferred),
        ("--release", 0, Literal),
        ("#{run.id}", 1, Deferred),
        ("##{", 0, String),
        ("&&", 0, Structure),
        ("echo", 0, Identity),
        (" done", 0, Deferred),
        ("if", 0, Structure),
        ("fail", 0, Identity),
        ("\"build failed: ", 0, String),
        ("#{reply.error.message}", 0, Deferred),
        ("afkd", 2, Identity),
        ("set_capacity", 0, Plain),
        ("\"heavy\"", 0, String),
        ("heavy", 2, Plain),
        ("2", 0, Literal),
        ("jailed", 0, Structure),
        ("repo_only", 1, Identity),
        ("sh", 1, Identity),
        ("with", 0, Structure),
        ("queue", 1, Identity),
        ("for", 0, Structure),
        (" in ", 0, Structure),
        ("..<", 0, Structure),
        ("len", 0, Identity),
        // After a `.`, a package's member paints plain.
        ("map", 0, Identity),
        ("has_key", 0, Plain),
        ("list", 0, Identity),
        ("contains", 0, Plain),
        ("list", 1, Identity),
        ("slice", 0, Plain),
        ("list", 2, Identity),
        ("sort", 0, Plain),
        ("map", 1, Identity),
        ("keys", 0, Plain),
        ("inspect", 0, Identity),
        ("time", 0, Identity),
        ("sleep", 0, Plain),
        ("1s", 0, Literal),
        ("Blocked", 0, Identity),
        ("false", 0, Literal),
        ("self", 0, Structure),
        ("??", 1, Structure),
        ("\"1.5\"", 0, String),
        ("0.92", 0, Literal),
        ("return", 0, Structure),
        ("true", 0, Literal),
        ("Target", 0, Identity),
        ("struct", 1, Structure),
        ("str", 2, Identity),
        ("proc", 0, Structure),
        ("STAGING", 0, Identity),
        ("deploy", 0, Identity),
        ("Target", 1, Identity),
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
fn ok_is_the_prelude_function_only_before_a_paren() {
    // `ok(…)` is the prelude's, like `len(…)`; a field `ok:` and a member `.ok` keep the ink.
    let src = "x := ok(fs.glob(\"*\")) ?? [ ]\nr := { ok: 1 }\ny := r.ok\n";
    assert_eq!(role_of(src, "ok", 0), Role::Identity);
    assert_eq!(role_of(src, "ok", 1), Role::Plain);
    assert_eq!(role_of(src, "ok", 2), Role::Plain);
    assert_tiles(src);
}

#[test]
fn test_paints_as_a_keyword_only_where_a_string_names_the_test() {
    // The grammar's `keyword-control` reads `test` by what follows it (§3.8): a member after a
    // dot, a map's key and a call's name keep the ink.
    let src =
        "test \"rejects a full stop\" {\n  r := { test: 1 }\n  x := r.test\n  y := f(test=1)\n}\n";
    assert_eq!(role_of(src, "test", 0), Role::Structure);
    for nth in 1..4 {
        assert_eq!(role_of(src, "test", nth), Role::Plain, "test #{nth}");
    }
    assert_tiles(src);
}

#[test]
fn a_body_header_paints_its_constant_and_its_struct_as_names() {
    // `NAME :: Struct {` and `NAME :: pkg.Struct {` paint the constant's name and the struct's
    // name, which a capital makes a type, as names; a dotted value's member does not, and its
    // package paints by its position before the `.`, as every package does.
    let src = "LOCAL :: deploy.Target { host \"ünï ✓\" }\nSTAGING :: Target {\n  on_done proc() {\n    $ echo 日本\n  }\n}\nREPO :: shared.repo\nlater :: deploy.Target\n";
    assert_eq!(role_of(src, "LOCAL", 0), Role::Identity);
    assert_eq!(role_of(src, "deploy", 0), Role::Identity);
    assert_eq!(role_of(src, "Target", 0), Role::Identity);
    assert_eq!(role_of(src, "STAGING", 0), Role::Identity);
    assert_eq!(role_of(src, "Target", 1), Role::Identity);
    assert_eq!(role_of(src, "shared", 0), Role::Identity);
    assert_eq!(role_of(src, "repo", 0), Role::Plain);
    assert_eq!(role_of(src, "deploy", 1), Role::Identity);
    assert_tiles(src);
}

#[test]
fn an_agent_block_names_its_kind_as_a_service_does() {
    // `agent(kind)` paints the word as structure and its kind as a name, as `service(kind)`
    // does; after a `.`, `claude.agent(…)` is a package's member and keeps the ink.
    let src = "critic :: agent(claude) -> Verdict {\n  model \"opus — 日本\"\n}\nfast :: agent(kanban.fast)\n\
               go :: proc() {\n  writer := claude.agent(model=\"haiku\")\n}\n";
    assert_eq!(role_of(src, "agent", 0), Role::Structure);
    assert_eq!(role_of(src, "claude", 0), Role::Identity);
    assert_eq!(role_of(src, "agent", 1), Role::Structure);
    assert_eq!(role_of(src, "kanban.fast", 0), Role::Identity);
    assert_eq!(role_of(src, "claude", 1), Role::Identity);
    assert_eq!(role_of(src, "agent", 2), Role::Plain);
    assert_tiles(src);
}

#[test]
fn nil_is_a_literal_and_the_optional_mark_binds_like_coalesce() {
    let src =
        "check :: proc(path: str?) -> int, Problem? {\n  return 1, path ?? nil // 日本 ✓\n}\n";
    assert_eq!(role_of(src, "nil", 0), Role::Literal);
    assert_eq!(role_of(src, "?", 0), Role::Structure);
    assert_eq!(role_of(src, "?", 1), Role::Structure);
    assert_eq!(role_of(src, "??", 0), Role::Structure);
    assert_tiles(src);
}

#[test]
fn nil_paints_as_a_literal_as_a_results_value_type_too() {
    let src = "import \"std:fs\"\n\nmake :: proc(p: str) -> result[nil, fs.Error] {\n  \
               Ok() // 日本 ✓\n}\n";
    assert_eq!(role_of(src, "nil", 0), Role::Literal);
    assert_tiles(src);
}

#[test]
fn a_pipe_paints_as_the_plain_operators_do() {
    // `|>` takes the ink `+`, `==` and `&&` take, over a chain broken before each step.
    let src = "go :: proc(xs: list[str]) {\n  n := xs |> len + 1\n    |> str.from_int // 日本 ✓\n  ok := n == \"2\" && xs |> list.contains(\"名\")\n}\n";
    let plus = role_of(src, "+", 0);
    for (needle, nth) in [("|>", 0), ("|>", 1), ("|>", 2), ("==", 0), ("&&", 0)] {
        assert_eq!(role_of(src, needle, nth), plus, "{needle:?} #{nth}");
    }
    assert_tiles(src);
}

#[test]
fn only_binding_and_the_shell_mark_are_the_operator() {
    // The two marks where a value moves take the operator role; every other operator
    // stays structure, on one line each so a multi-token mark cannot hide in a neighbour.
    let src = "x :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    n := 1 ?? 2 // 日本 ✓\n    a(`\n      ship it\n    `\n    )\n    pick := sel? -> b\n    m ~ \"x\"\n    $ echo \"#{n}\"\n  }\n}\n";
    for (needle, nth, role) in [
        ("::", 0, Role::Structure),
        (":=", 0, Role::Operator),
        ("??", 0, Role::Structure),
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
    let src = "Check :: struct { run: proc(dir: str) -> bool }\n\nretry :: proc(step: proc(d: str) -> bool, hooks: list[(proc() -> bool)?]) -> proc() {\n  f: proc(x: int) = noop // 日本\n}\n";
    for nth in 0..6 {
        assert_eq!(role_of(src, "proc", nth), Role::Structure, "proc #{nth}");
    }
    for nth in 0..4 {
        assert_eq!(role_of(src, "->", nth), Role::Structure, "-> #{nth}");
    }
    assert_eq!(role_of(src, "bool", 0), role_of(src, "str", 1));
    assert_tiles(src);
}

#[test]
fn a_proc_types_marks_paint_as_a_declarations_do() {
    // A proc type writes its parameters as a declaration does (§5.1): its `~` is the
    // structure a declaration's is, and its `= _` the ink a default's `=` and a plain name
    // are, while the types keep their roles.
    use Role::*;
    let src = "retry :: proc(cmd: str, tries := 3, ~pause := 5s) -> bool { true }\n\nrun_tests :: proc(step: proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool) {\n  _ = step(\"cargo test — テスト\", pause=1m)\n}\n";
    assert_roles(
        src,
        &[
            ("~", 0, Structure),
            ("~", 1, Structure),
            ("int", 0, Identity),
            ("duration", 0, Identity),
            ("= _", 0, Plain),
            ("= _", 1, Plain),
            ("->", 1, Structure),
            ("bool", 1, Identity),
        ],
    );
}

#[test]
fn a_type_alias_paints_as_a_declaration_and_its_type() {
    // An alias (§5.12) is a declaration whose value is a type: its name is the identity a
    // declared name is, its blockless `proc` the structure a proc type's is, and its type's
    // words keep the roles they have in a parameter, a package's type and a local alias's
    // included. The package before a `.` paints by its position, as every package does.
    use Role::*;
    let src = "/// One step of a check — 一歩.\nStep   :: proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool\nPaths  :: list[str]\nOwners :: map[str, str]?\nMine   :: shared.Steps\n\nrun_all :: proc(step: Step, dirs: Paths, mine: shared.Steps) {\n  Pick :: proc(n: int) -> bool\n  $ echo #{len(dirs)} ✓\n}\n";
    assert_roles(
        src,
        &[
            ("/// One step of a check — 一歩.", 0, Aside),
            ("Step", 0, Identity),
            ("::", 0, Structure),
            ("proc", 0, Structure),
            ("str", 0, Identity),
            ("~", 0, Structure),
            ("duration", 0, Identity),
            ("= _", 0, Plain),
            ("= _", 1, Plain),
            ("->", 0, Structure),
            ("bool", 0, Identity),
            ("Paths", 0, Identity),
            ("list", 0, Identity),
            ("Owners", 0, Identity),
            ("map", 0, Identity),
            ("?", 0, Structure),
            ("Mine", 0, Identity),
            ("shared", 0, Identity),
            ("Steps", 0, Identity),
            ("Step", 1, Identity),
            ("Paths", 1, Identity),
            ("shared", 1, Identity),
            ("Steps", 1, Identity),
            ("Pick", 0, Identity),
            ("proc", 2, Structure),
            ("bool", 1, Identity),
        ],
    );
}

#[test]
fn a_slot_naming_a_proc_paints_both_words_plain() {
    // A slot's key is a setting key and the proc it names is a name, as in a call: both
    // are the ink, while an imported proc's package paints by its position before the `.`,
    // as every package does, and a slot written in place still opens on `proc`.
    let src = "ship :: service(manual) {\n  work_dir \"/srv/app — 日本\"\n  on_run   build\n  on_stop  deploy.tidy\n  on_start proc() {\n    $ echo ✓\n  }\n}\n";
    for (needle, nth) in [
        ("on_run", 0),
        ("build", 0),
        ("on_stop", 0),
        ("tidy", 0),
        ("on_start", 0),
    ] {
        assert_eq!(role_of(src, needle, nth), Role::Plain, "{needle:?} #{nth}");
    }
    assert_eq!(role_of(src, "deploy", 0), Role::Identity);
    assert_eq!(role_of(src, "proc", 0), Role::Structure);
    assert_tiles(src);
}

#[test]
fn afkd_is_a_namespace_only_before_a_dot() {
    // `afkd` paints as the runtime's package only when a `.` follows it, and `core`, its
    // retired name, is a word like any other: the ink on its own, and before a `.` a
    // package by its position, as a local there is.
    let src =
        "halt :: proc(afkd: str, core: afkd.Service) {\n  _ = afkd.stop(core.name) // 日本\n  \
               $ echo #{afkd} #{core.name}\n}\n";
    assert_eq!(role_of(src, "afkd", 0), Role::Plain);
    assert_eq!(role_of(src, "afkd", 1), Role::Identity);
    assert_eq!(role_of(src, "Service", 0), Role::Identity);
    assert_eq!(role_of(src, "afkd", 2), Role::Identity);
    assert_eq!(role_of(src, "stop", 0), Role::Plain);
    assert_eq!(role_of(src, "core", 0), Role::Plain);
    assert_eq!(role_of(src, "core", 1), Role::Identity);
    assert_tiles(src);
}

#[test]
fn a_word_before_a_dot_paints_as_a_package() {
    // Any lower-case word right before a `.` is a package, by its position alone and alike
    // for every package: an agent kind's, a plugin's, a std one, and a local, which nothing
    // in its position tells apart. A word right after a `.` is a member, and a word before
    // `..<` none; a word with a role of its own keeps it.
    use Role::*;
    let src = "import \"ai:mock\"\n\nreviewer :: mock.agent(model=\"m — 日本\")\n\n\
               ship :: service(manual) {\n  on_run proc() {\n    sess := mock.session(reviewer)\n    \
               reply := sess.consult(\"日本 ✓ — review\")\n    tracker.move_to(card, \"Done\")\n    \
               _ = deploy.claim\n    port := svc.0.port\n    why := reply.error.message\n    \
               when := run.time.unix\n    for i in first..<last {\n      n := int.from_str(\"4#{i}\")\n    }\n    \
               t := str.trim(_pad.text)\n    u := service.x + self.name\n  }\n}\n";
    assert_roles(
        src,
        &[
            ("mock", 1, Identity),
            ("agent", 0, Plain),
            ("mock", 2, Identity),
            ("session", 0, Plain),
            ("sess", 2, Identity),
            ("consult", 0, Plain),
            ("tracker", 0, Identity),
            ("move_to", 0, Plain),
            ("deploy", 0, Identity),
            ("claim", 0, Plain),
            ("svc", 0, Identity),
            ("port", 1, Plain),
            ("reply", 1, Identity),
            ("error", 0, Plain),
            ("message", 0, Plain),
            ("run", 1, Identity),
            ("time", 0, Plain),
            ("first", 0, Plain),
            ("int", 0, Identity),
            ("from_str", 0, Plain),
            ("str", 1, Identity),
            ("trim", 0, Plain),
            ("_pad", 0, Identity),
            ("service", 1, Structure),
            ("self", 0, Structure),
        ],
    );
}

#[test]
fn time_is_a_namespace_only_before_a_dot() {
    // `time` is a common field and local name, so like `afkd` it paints as the std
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
fn int_and_float_are_packages_before_a_dot() {
    // `int` and `float` are names as types, as the prelude's conversions before a `(`, and
    // as the `std:int` and `std:float` packages before a `.`; a field after a `.` keeps the
    // ink.
    use Role::*;
    let src = "count :: proc(s: str, x: float) -> int {\n  n := ok(int.from_str(s)) ?? int(x)\n  t := float.to_str(x) // 日本 ✓\n  return n + row.int\n}\n";
    assert_roles(
        src,
        &[
            ("float", 0, Identity),
            ("int", 0, Identity),
            ("int", 1, Identity),
            ("from_str", 0, Plain),
            ("int", 2, Identity),
            ("float", 1, Identity),
            ("to_str", 0, Plain),
            ("int", 3, Plain),
        ],
    );
    assert_tiles(src);
}

#[test]
fn json_is_a_namespace_only_before_a_dot() {
    // Like `time`, `json` paints as the std package only when a `.` follows it.
    let src = "ids :: proc(json: str) -> list[str] {\n  ids := ok(json.decode[list[str]](json)) ?? [ ]\n  return ids // 日本 ✓\n}\n";
    assert_eq!(role_of(src, "json", 0), Role::Plain);
    assert_eq!(role_of(src, "json", 1), Role::Identity);
    assert_eq!(role_of(src, "decode", 0), Role::Plain);
    assert_eq!(role_of(src, "json", 2), Role::Plain);
    assert_tiles(src);
}

#[test]
fn io_is_a_namespace_only_before_a_dot() {
    // Like `json`, `io` paints as the std package only when a `.` follows it.
    let src = "consult :: proc(io: str) -> str {\n  line := io.read_line(io) ?? io\n  return line // 日本 ✓\n}\n";
    assert_eq!(role_of(src, "io", 0), Role::Plain);
    assert_eq!(role_of(src, "io", 1), Role::Identity);
    assert_eq!(role_of(src, "read_line", 0), Role::Plain);
    assert_eq!(role_of(src, "io", 2), Role::Plain);
    assert_eq!(role_of(src, "io", 3), Role::Plain);
    assert_tiles(src);
}

#[test]
fn os_is_a_namespace_only_before_a_dot() {
    // Like `io`, `os` paints as the std package only when a `.` follows it.
    let src = "find :: proc(os: str) -> str {\n  path := os.which(os) ?? os\n  return path // 日本 ✓\n}\n";
    assert_eq!(role_of(src, "os", 0), Role::Plain);
    assert_eq!(role_of(src, "os", 1), Role::Identity);
    assert_eq!(role_of(src, "which", 0), Role::Plain);
    assert_eq!(role_of(src, "os", 2), Role::Plain);
    assert_eq!(role_of(src, "os", 3), Role::Plain);
    assert_tiles(src);
}

#[test]
fn path_is_a_namespace_only_before_a_dot() {
    // Like `os`, `path` paints as the std package only when a `.` follows it.
    let src = "log :: proc(path: str) -> str {\n  path := path.join([ path, \"rapport — 日本.md\" ])\n  return path\n}\n";
    assert_eq!(role_of(src, "path", 0), Role::Plain);
    assert_eq!(role_of(src, "path", 1), Role::Plain);
    assert_eq!(role_of(src, "path", 2), Role::Identity);
    assert_eq!(role_of(src, "join", 0), Role::Plain);
    assert_eq!(role_of(src, "path", 3), Role::Plain);
    assert_eq!(role_of(src, "path", 4), Role::Plain);
    assert_tiles(src);
}

#[test]
fn str_is_the_type_and_before_a_dot_the_package() {
    // `str` paints as the text type wherever a type is written, and as the std package when
    // a `.` follows it; the package's own proc after the `.` keeps the ink.
    let src = "tidy :: proc(text: str) -> str {\n  text := str.trim(text) // rapport — 日本\n  return text\n}\n";
    assert_eq!(role_of(src, "str", 0), Role::Identity);
    assert_eq!(role_of(src, "str", 1), Role::Identity);
    assert_eq!(role_of(src, "str", 2), Role::Identity);
    assert_eq!(role_of(src, "trim", 0), Role::Plain);
    assert_eq!(role_of(src, "text", 2), Role::Plain);
    assert_tiles(src);
}

#[test]
fn bool_is_the_type_and_before_a_dot_the_package() {
    // `bool` paints as the type wherever a type is written, and as the std package when a
    // `.` follows it; the package's own procs after the `.` keep the ink.
    let src = "verbose :: proc(flag: str) -> bool? {\n  on: bool = bool.parse_str(flag) ?? false // 日本\n  return ok(bool.from_str(bool.to_str(on)))\n}\n";
    for nth in 0..5 {
        assert_eq!(role_of(src, "bool", nth), Role::Identity, "bool #{nth}");
    }
    assert_eq!(role_of(src, "parse_str", 0), Role::Plain);
    assert_eq!(role_of(src, "from_str", 0), Role::Plain);
    assert_eq!(role_of(src, "to_str", 0), Role::Plain);
    assert_eq!(role_of(src, "flag", 1), Role::Plain);
    assert_tiles(src);
}

#[test]
fn string_is_a_plain_name() {
    // `string` is no type word: a local, a field or a parameter of that name keeps the ink,
    // and so does the word where a type is written, which the language refuses.
    let src = "label :: proc(string: str) -> string {\n  string := str.upper(string) // 日本\n  return string\n}\n";
    for nth in 0..5 {
        assert_eq!(role_of(src, "string", nth), Role::Plain, "string {nth}");
    }
    // The needle matches inside `string` too: the 2nd `str` is the type, the 5th the package.
    assert_eq!(role_of(src, "str", 1), Role::Identity);
    assert_eq!(role_of(src, "str", 4), Role::Identity);
    assert_tiles(src);
}

#[test]
fn re_is_a_namespace_only_before_a_dot() {
    // Like `os`, `re` paints as the std package only when a `.` follows it.
    let src = "scan :: proc(re: str) -> bool {\n  hit := ok(re.match(re, \"日本 ✓\")) ?? false\n  return hit // re\n}\n";
    assert_eq!(role_of(src, "re", 0), Role::Plain);
    assert_eq!(role_of(src, "re", 1), Role::Identity);
    assert_eq!(role_of(src, "match", 0), Role::Plain);
    assert_eq!(role_of(src, "re", 2), Role::Plain);
    assert_tiles(src);
}

#[test]
fn match_is_a_keyword_only_where_a_statement_starts() {
    // `match` before the value it matches starts a statement; before a string, `:=` or
    // after a dot it is a name, as fswatch's setting, a local and `re.match` are.
    let src = "docs :: service(fswatch) {\n  match \"**/*.md\"\n  on_run proc(run: afkd.Run, changes: list[str]) {\n    match lane_of(changes[0]) {\n      Ok(lane) => $ echo #{lane}\n      Err(_) => io.println(\"日本 ✓\")\n    }\n    hit := ok(re.match(\"^x\", changes[0])) ?? false\n  }\n}\n\nlane_of :: proc(name: str) -> result[int, str] {\n  return Err(name)\n}\n";
    assert_eq!(role_of(src, "match", 0), Role::Plain);
    assert_eq!(role_of(src, "match", 1), Role::Structure);
    assert_eq!(role_of(src, "=>", 0), Role::Structure);
    assert_eq!(role_of(src, "Ok", 0), Role::Identity);
    assert_eq!(role_of(src, "Err", 0), Role::Identity);
    assert_eq!(role_of(src, "match", 2), Role::Plain);
    assert_eq!(role_of(src, "result", 0), Role::Identity);
    assert_eq!(role_of(src, "Err", 1), Role::Identity);
    assert_tiles(src);
    let local = "go :: proc() {\n  match := 1\n  result := match\n}\n";
    assert_eq!(role_of(local, "match", 0), Role::Plain);
    assert_eq!(role_of(local, "result", 0), Role::Plain);
    assert_eq!(role_of(local, "match", 1), Role::Plain);
}

#[test]
fn math_is_a_namespace_only_before_a_dot() {
    // Like `os`, `math` paints as the std package only when a `.` follows it.
    let src = "total :: proc(math: list[int]) -> int {\n  sum := math.sum(math)\n  return sum // math 日本 ✓\n}\n";
    assert_eq!(role_of(src, "math", 0), Role::Plain);
    assert_eq!(role_of(src, "math", 1), Role::Identity);
    assert_eq!(role_of(src, "sum", 1), Role::Plain);
    assert_eq!(role_of(src, "math", 2), Role::Plain);
    assert_tiles(src);
}

#[test]
fn rnd_is_a_namespace_only_before_a_dot() {
    // `rnd` paints as the std package by its position before a `.` alone, as every package
    // does, so a parameter or a local named `rnd` stays a plain word, and in a comment an aside.
    let src = "pick :: proc(rnd: int) -> int {\n  rnd := rnd.int(0, 6) + rnd\n  return rnd // rnd 日本 ✓\n}\n";
    assert_eq!(role_of(src, "rnd", 0), Role::Plain);
    assert_eq!(role_of(src, "rnd", 1), Role::Plain);
    assert_eq!(role_of(src, "rnd", 2), Role::Identity);
    assert_eq!(role_of(src, "rnd", 3), Role::Plain);
    assert_eq!(role_of(src, "rnd", 4), Role::Plain);
    assert_eq!(role_of(src, "rnd", 5), Role::Aside);
    assert_tiles(src);
}

#[test]
fn fn_is_a_namespace_only_before_a_dot() {
    // `fn` paints as the std package by its position before a `.` alone, as every package
    // does, so `fn` before a name, the habit error's word, stays plain, and so does one in a
    // comment's aside.
    let src = "fn deploy(repo) {\n}\n\nall :: proc(xs: list[int]) -> list[int] {\n  fn.compose(all, all) // fn 日本 ✓\n}\n";
    assert_eq!(role_of(src, "fn", 0), Role::Plain);
    assert_eq!(role_of(src, "fn", 1), Role::Identity);
    assert_eq!(role_of(src, "fn", 2), Role::Aside);
    assert_tiles(src);
}

#[test]
fn csv_is_a_namespace_only_before_a_dot() {
    // Like `os`, `csv` paints as the std package only when a `.` follows it.
    let src = "count :: proc(csv: str) -> int {\n  rows := ok(csv.decode_rows(csv)) ?? [ ]\n  return len(rows) // csv 日本 ✓\n}\n";
    assert_eq!(role_of(src, "csv", 0), Role::Plain);
    assert_eq!(role_of(src, "csv", 1), Role::Identity);
    assert_eq!(role_of(src, "decode_rows", 0), Role::Plain);
    assert_eq!(role_of(src, "csv", 2), Role::Plain);
    assert_tiles(src);
}

#[test]
fn net_is_a_namespace_only_before_a_dot() {
    // Like `csv`, `net` paints as the std package only when a `.` follows it.
    let src = "ping :: proc(net: str) -> int {\n  resp := ok(net.http_get(net)) ?? fail()\n  return resp.status // net 日本 ✓\n}\n";
    assert_eq!(role_of(src, "net", 0), Role::Plain);
    assert_eq!(role_of(src, "net", 1), Role::Identity);
    assert_eq!(role_of(src, "http_get", 0), Role::Plain);
    assert_eq!(role_of(src, "net", 2), Role::Plain);
    assert_tiles(src);
}

#[test]
fn a_dollar_value_paints_as_a_dollar_line() {
    // Options after the `$` are deferred, as a `#{…}` is, a string in them a string; the
    // command word after them is a name as after a bare `$`.
    let options = "f :: proc() {\n  $(timeout=10m, cwd=\"w)b\") cargo test #{x}\n  r := $(capture=false)  ls -l\n}\n";
    for (needle, nth, role) in [
        ("$", 0, Role::Operator),
        ("(timeout=10m, cwd=", 0, Role::Deferred),
        ("\"w)b\"", 0, Role::String),
        (")", 2, Role::Deferred),
        ("cargo", 0, Role::Identity),
        (" test ", 0, Role::Deferred),
        ("#{x}", 0, Role::Deferred),
        ("$", 1, Role::Operator),
        ("(capture=false)", 0, Role::Deferred),
        ("ls", 1, Role::Identity),
        ("-l", 0, Role::Literal),
    ] {
        assert_eq!(role_of(options, needle, nth), role, "{needle:?} #{nth}");
    }
    assert_tiles(options);

    // After `:=`, `=` and `return` the `$` is the operator and the rest of the line the
    // shell's, a `//`, `}` and continuation included; the command word is a name, a flag a
    // literal, and the interpolation is deferred.
    let src = "f :: proc() -> afkd.Process_Result {\n  status := $ git status // 日本 }\n  _ = $ docker stop #{name}\n  return $ cargo test \\\n    --workspace\n}\n";
    for (needle, nth, role) in [
        ("$", 0, Role::Operator),
        ("git", 0, Role::Identity),
        (" status // 日本 }", 0, Role::Deferred),
        (":=", 0, Role::Operator),
        ("$", 1, Role::Operator),
        ("docker", 0, Role::Identity),
        (" stop ", 0, Role::Deferred),
        ("#{name}", 0, Role::Deferred),
        ("return", 0, Role::Structure),
        ("$", 2, Role::Operator),
        ("cargo", 0, Role::Identity),
        (" test \\\n    ", 0, Role::Deferred),
        ("--workspace", 0, Role::Literal),
    ] {
        assert_eq!(role_of(src, needle, nth), role, "{needle:?} #{nth}");
    }
    assert_tiles(src);
}

/// Asserts each `(needle, nth, role)` of `cases` over `src`, reporting every miss at once,
/// and that the pieces tile `src`.
fn assert_roles(src: &str, cases: &[(&str, usize, Role)]) {
    let wrong: Vec<String> = cases
        .iter()
        .filter_map(|&(needle, nth, role)| {
            let got = role_of(src, needle, nth);
            (got != role).then(|| format!("{needle:?} #{nth} is {got:?}, not {role:?}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_tiles(src);
}

#[test]
fn a_slots_proc_paints_as_it_does_in_a_declaration() {
    // A slot is a setting whose value is a proc, and its `proc` is the keyword a
    // declaration's is, however its parameter list is laid out.
    use Role::*;
    let src = "go :: proc(x: int) { }\n\nwarm :: service(manual) {\n  on_start proc() { }\n  on_run proc(run: afkd.Run) {\n    $ echo 日本 🚀\n  }\n  on_stop proc(\n  ) { }\n}\n";
    assert_roles(
        src,
        &[
            ("proc", 0, Structure),
            ("proc", 1, Structure),
            ("proc", 2, Structure),
            ("proc", 3, Structure),
            ("on_run", 0, Plain),
        ],
    );
}

#[test]
fn bare_members_are_capitalised_names_and_field_access_is_not() {
    // A member is written bare, so it paints as any capitalised name does, a type's; the `.`
    // of a field, of a call's or an index's result, of a copy index and the point in a float
    // are not a value's.
    use Role::*;
    let src = "triage :: proc(verdict: Verdict) -> Verdict {\n  if verdict == Blocked {\n    return Blocked\n  }\n  board.move_to(card, \"In Progress\", at=Top)\n  ok := fs.is_file(path) && list.contains(stages, Canary)\n  r := \"a\".len + 1.5 + svc.0.port + parse(x).y + seen[0].z\n  for _ in 0..<3 { log(Rejected) } // 日本 ✓\n  return Approved\n}\n";
    assert_roles(
        src,
        &[
            ("Blocked", 0, Identity),
            ("Blocked", 1, Identity),
            ("Top", 0, Identity),
            ("Canary", 0, Identity),
            ("Rejected", 0, Identity),
            ("Approved", 0, Identity),
            ("fs", 0, Identity),
            (".is_file", 0, Plain),
            ("move_to", 0, Plain),
            ("1.5", 0, Literal),
            (".port", 0, Plain),
            (".y", 0, Plain),
            (".z", 0, Plain),
            ("\"a\"", 0, String),
            ("len", 0, Identity),
            ("0", 2, Literal),
            ("..<", 0, Structure),
            ("3", 0, Literal),
        ],
    );
}

#[test]
fn primitive_types_are_names_and_int_float_calls_stay_the_prelude() {
    // A primitive type is a name wherever it is written; `int` and `float` before a `(` are
    // the prelude's conversions, and a name after a `.`, a package's proc or a field, keeps
    // the ink.
    use Role::*;
    let src = "prompt :: proc(name: str) -> str {\n  return name\n}\n\nratio :: proc(n: int, total: float, ok: bool, wait: duration) -> list[str]? {\n  seen: map[str, bool] = {}\n  a := int(x) + float (y) + rnd.int(x) + rnd.int\n  b := row.string + row.bool(x) // ünï\n  list := 1\n  return nil\n}\n";
    assert_roles(
        src,
        &[
            ("str", 0, Identity),
            ("str", 1, Identity),
            ("int", 0, Identity),
            ("float", 0, Identity),
            ("bool", 0, Identity),
            ("duration", 0, Identity),
            ("list", 0, Identity),
            ("str", 2, Identity),
            ("map", 0, Identity),
            ("bool", 1, Identity),
            ("int", 1, Identity),
            ("float", 1, Identity),
            ("int", 2, Identity),
            ("int", 3, Plain),
            ("string", 0, Plain),
            ("bool", 2, Plain),
            ("list", 1, Plain),
        ],
    );
}

#[test]
fn a_pascal_case_type_paints_as_a_type_where_it_is_declared_and_used() {
    // A type cased as one loads, so it paints as an `Ada_Case` one does, the grammar's
    // `type-name`, at its declaration and at each use: `PascalCase`, and a name with an
    // acronym in it, `Http_request`, `HTTP_request` or `HTTPRequest`. A constant, a lone
    // capital and a lower-case name paint by their own case.
    use Role::*;
    let src = "DeployTarget :: struct { host: str }\nHttpRequest :: struct { url: str }\nHttp2Request :: HttpRequest\nHttp_request :: struct { url: str }\nHTTP_request :: struct { url: str }\nHTTPRequest :: struct { url: str }\nGIT_WRITES :: 3\nN :: 2\n\nsend :: proc(dest: DeployTarget, req: Http2Request, a: Http_request, b: HTTP_request, c: HTTPRequest) -> list[HttpRequest] {\n  target := DeployTarget{ host: \"日本 ✓\" }\n  count := GIT_WRITES + N\n  return [ HttpRequest{ url: dest.host } ]\n}\n";
    assert_roles(
        src,
        &[
            ("DeployTarget", 0, Identity),
            ("DeployTarget", 1, Identity),
            ("DeployTarget", 2, Identity),
            ("HttpRequest", 0, Identity),
            ("HttpRequest", 1, Identity),
            ("HttpRequest", 2, Identity),
            ("HttpRequest", 3, Identity),
            ("Http2Request", 0, Identity),
            ("Http2Request", 1, Identity),
            ("Http_request", 0, Identity),
            ("Http_request", 1, Identity),
            ("HTTP_request", 0, Identity),
            ("HTTP_request", 1, Identity),
            ("HTTPRequest", 0, Identity),
            ("HTTPRequest", 1, Identity),
            ("GIT_WRITES", 1, Identity),
            ("N", 1, Identity),
            ("dest", 0, Plain),
            ("target", 0, Plain),
            ("count", 0, Plain),
        ],
    );
}

#[test]
fn a_word_paints_as_a_type_by_its_case_alone() {
    // A word is a type when it starts with a capital, holds a small letter and has only
    // letters, digits and `_`: `Ada_Case`, `PascalCase`, and words in neither case such as
    // `HttpAPI` or `HTTPRequest`. A word in capitals only is a constant, and a word that
    // starts small is a name.
    use Role::*;
    let src = "x := DeployTargetV2 + Deploy_TargetV2 + Http2 + Repo + Build_Report + X1 + SHA256SUM + HTTPRequest + HTTP_REQUEST + mixedCase + lower_snake + Deploy_ + Ab + HttpAPI + Http_API\n";
    assert_roles(
        src,
        &[
            ("DeployTargetV2", 0, Identity),
            ("Deploy_TargetV2", 0, Identity),
            ("Http2", 0, Identity),
            ("Repo", 0, Identity),
            ("Build_Report", 0, Identity),
            ("X1", 0, Identity),
            ("SHA256SUM", 0, Identity),
            ("HTTPRequest", 0, Identity),
            ("HTTP_REQUEST", 0, Identity),
            ("mixedCase", 0, Plain),
            ("lower_snake", 0, Plain),
            ("Deploy_", 1, Identity),
            ("Ab", 0, Identity),
            ("HttpAPI", 0, Identity),
            ("Http_API", 0, Identity),
        ],
    );
}

#[test]
fn the_global_types_paint_before_a_bracket_and_a_local_named_list_elsewhere() {
    // `list`, `map` and `result` before a `[` paint as the types they are; a local named
    // `list`, `map` or `result` is a plain name, but before a `[`, where nothing tells an
    // index from a type, it paints as the type does.
    use Role::*;
    let src = "lanes :: proc(names: list[str], owners: map[str, int]) -> result[int, str] {\n  list := [ \"日本\", \"Zoë\" ]\n  map := { a: 1 }\n  result := list[0]\n  return Ok(map[\"a\"] + len(result))\n}\n";
    assert_roles(
        src,
        &[
            ("list", 0, Identity),
            ("map", 0, Identity),
            ("result", 0, Identity),
            ("list", 1, Plain),
            ("map", 1, Plain),
            ("result", 1, Plain),
            ("list", 2, Identity),
            ("map", 2, Identity),
            ("result", 2, Plain),
        ],
    );
    assert_tiles(src);
}

#[test]
fn as_after_an_import_path_is_structure() {
    // `as` after an import's path is the keyword, the path keeps its own colour, and the
    // name it binds is plain, as is an `as` anywhere else.
    use Role::*;
    let src = "import \"std:fs\" as files\nimport \"@afkd/x\" as y\nimport \"shared\"\nimport \"@acme/kanban\"\nimport \"clients/acme\"   as   acme\nimport \"a\\\\b\" as c\nas := 1 // 日本\n";
    assert_roles(
        src,
        &[
            ("\"std:fs\"", 0, String),
            ("as", 0, Structure),
            ("files", 0, Plain),
            ("\"@afkd/x\"", 0, Identity),
            ("as", 1, Structure),
            ("\"shared\"", 0, String),
            ("\"@acme/kanban\"", 0, Identity),
            ("as", 2, Structure),
            ("acme", 2, Plain),
            // A `\` in the path is past what the grammar's `[^"\\]*` reads.
            ("as", 3, Plain),
            ("as", 4, Plain),
        ],
    );
}

#[test]
fn claude_codex_webhook_are_namespaces_before_a_dot() {
    // The std packages that are also kinds name the package before a `.`, as in the call
    // that makes an agent, a kind inside `service(…)`, and a plain local anywhere else.
    use Role::*;
    let src = "coder :: claude.agent(model=\"opus\")\n\nhook :: service(webhook) {\n  on_request proc(req: webhook.Request) -> claude.Reply {\n    s := claude.session(coder)\n    r := codex.session(x)\n    claude := 1 // ✓\n  }\n}\n";
    assert_roles(
        src,
        &[
            ("claude", 0, Identity),
            ("webhook", 0, Identity),
            ("webhook", 1, Identity),
            ("Request", 0, Identity),
            ("claude", 1, Identity),
            ("claude", 2, Identity),
            ("session", 0, Plain),
            ("codex", 0, Identity),
            ("claude", 3, Plain),
        ],
    );
}

#[test]
fn a_dollar_line_paints_its_shell() {
    // The command words, operators, quotes, flags, variables and a `# comment` of a `$`
    // line, with every `#{…}` afkd's: inside quotes and comments, after a `$`, and never a
    // comment itself.
    use Role::*;
    let src = "run :: proc(dir: str, name: str) {\n  r := $ git -C #{dir} log -1 --format=\"Latest: %h (%cr)\" origin/main\n  $ echo \"#{name}\" | wc -c # count\n  $ curl x ; } 'a #{b} c' ${X:-#{y}} $HOME 2>&1 \\\n    && pnpm build \"--filter=ü $V \\\" x\" # tail #{z}\n  $ echo ##{x} a#b \\\"q\\\" $#{n} >> out.log; ls|wc -l\n}\n";
    assert_roles(
        src,
        &[
            ("git", 0, Identity),
            ("-C", 0, Literal),
            ("dir", 1, Deferred),
            (" log ", 0, Deferred),
            ("-1", 0, Literal),
            ("--format=", 0, Literal),
            ("\"Latest: %h (%cr)\"", 0, String),
            (" origin/main", 0, Deferred),
            ("echo", 0, Identity),
            ("\"", 2, String),
            ("#{name}", 0, Deferred),
            ("|", 0, Structure),
            ("wc", 0, Identity),
            ("-c", 0, Literal),
            ("# count", 0, Aside),
            ("curl", 0, Identity),
            (";", 0, Structure),
            (" } ", 0, Deferred),
            ("'a ", 0, String),
            ("#{b}", 0, Deferred),
            (" c'", 0, String),
            ("${X:-", 0, Deferred),
            ("#{y}", 0, Deferred),
            ("$HOME", 0, Deferred),
            ("2", 0, Deferred),
            (">", 0, Structure),
            ("&", 0, Structure),
            ("1 \\\n    ", 0, Deferred),
            ("&&", 0, Structure),
            ("pnpm", 0, Identity),
            ("\"--filter=ü ", 0, String),
            ("$V", 0, Deferred),
            ("\\\" x\"", 0, String),
            ("# tail ", 0, Aside),
            ("#{z}", 0, Deferred),
            ("##{", 0, String),
            ("x} a#b \\\"q\\\" $", 0, Deferred),
            ("#{n}", 0, Deferred),
            (">>", 0, Structure),
            (";", 1, Structure),
            ("ls", 0, Identity),
            ("wc", 1, Identity),
            ("-l", 0, Literal),
        ],
    );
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
    assert_eq!(highlight(""), Vec::<(Span, Role)>::new());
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
        "$ echo \"unclosed \\\n  'x",
        "$ ${",
        "$ #",
        "$ a | ",
        "$ ${a #{b",
        "x := .",
        "import \"a\" as",
    ] {
        assert_tiles(src);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2048))]

    /// Over a soup of the characters every construct turns on, the pieces tile the input.
    #[test]
    fn any_input_tiles(
        src in "[a-zA-Z0-9 \t\r\n\"'\\\\#{}()\\[\\]$`/*!<>:=.~|&?+;,é名🦀_-]{0,64}"
    ) {
        assert_tiles(&src);
    }

    /// And over source built from the language's own words.
    #[test]
    fn any_word_soup_tiles(
        words in prop::collection::vec(
            prop::sample::select(vec![
                "service", "agent", "(", ")", "::", "import", "\"@a/b\"", "daemon", "afkd", ".",
                "jail", "jailed", "x", "Ab_Cd", "AB_1", "\n", " ", "`", "$ ", "#{", "}", "\"", "//",
                "/*", "*/", "[", "]", "1s", "2.5", "true", "self", "as", "str", "string", "list",
                "..<", "'", "-x", "|", "&&", ";",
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

#[test]
fn a_member_s_values_paint_as_types_built_and_bound() {
    // A member that carries values (§2.4) is written in a type's case, so it paints as one
    // beside its types; building one paints `Failed` as a capitalised name, as `Build.Running`
    // is, any `Enum.Member`, a type then a member; a pattern's places are names the arm binds.
    let src = "Build :: enum {\n  Queued,\n  /// It builds, on its lane — 日本.\n  Running(int),\n  Failed(str, int),\n}\n\nstate :: proc(ok: bool) -> Build {\n  if ok { return Failed(\"red ✓\", 101) }\n  Build.Running(2)\n}\n\nreport :: proc(b: Build) {\n  match b {\n    Failed(why, _) => fail(why)\n    _ => $ echo fine\n  }\n}\n";
    for (needle, nth, role) in [
        ("Running", 0, Role::Identity),
        ("int", 0, Role::Identity),
        ("Failed", 0, Role::Identity),
        ("str", 0, Role::Identity),
        ("int", 1, Role::Identity),
        ("Failed", 1, Role::Identity),
        ("101", 0, Role::Literal),
        ("Build", 2, Role::Identity),
        ("Running", 1, Role::Identity),
        ("Failed", 2, Role::Identity),
        ("why", 0, Role::Plain),
        ("_", 0, Role::Plain),
    ] {
        assert_eq!(role_of(src, needle, nth), role, "{needle:?} #{nth}");
    }
    assert_tiles(src);
}
