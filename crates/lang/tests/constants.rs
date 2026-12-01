//! The constant evaluator over real config trees (reference §5.2, §2.6, §3, §14.5,
//! §17.1): values as `Display` prints them, and the constants left without one. The
//! §16.3 "Constants" checks are the conformance cases in `tests/conformance/constants/`.

use std::fmt::Write as _;

use afkd_lang::ir::{Expr, StmtKind};
use afkd_lang::Value;
use afkd_lang::{resolve, InstalledPlugin, PluginShape};

use crate::support::{
    assert_check, assert_text, assert_typecheck, build_ir, config_dir, env_of, load_dir, provider,
    typecheck, values, with_env,
};

/// Each top-level name of package `pkg` of `dir`'s config and its value.
fn evaluated(
    dir: &std::path::Path,
    installed: &[InstalledPlugin],
    vars: &[(&str, &str)],
    pkg: &str,
) -> String {
    let program = load_dir(dir, installed);
    let env = env_of(vars);
    let resolved = resolve(&program, &with_env(installed, &env));
    values(&resolved, pkg)
}

#[test]
fn constants_evaluate() {
    let dir = config_dir(&[
        (
            "daemon.afk",
            r##"import "std:env"
import "std:list"
import "std:int"
import "std:bool"
import "std:duration"
import "shared"
import "@test/notes"

N      :: 1_000 * -2 + 10 / 3 - 1
LONG   :: 90m
BACK   :: -5m
TEXTS  :: "#{duration.to_str(LONG)} #{duration.to_str(1500ms)} #{int.to_str(N)} #{bool.to_str(true)} #{duration.to_str(0s)}"
CHECKS :: !(1 < 2) || 3 >= 3 && "a" < "b"
EQ     :: [ LIST == [ 1, 2, 3 ], SITES != { }, 30s == 30000ms ]
PROMPT :: `
  日本語 🦀 #{int.to_str(N)}
  ##{literal}
  `
LIST   :: list.concat([ 1 ], [ 2, 3 ])
SITES  :: {
  blog:     { dir: "/srv/blog", port: 8080 },
  "web-ui": { dir: "/srv/ui", port: 8081 },
}
BLOG   :: SITES["blog"]["dir"]
UI     :: SITES["web-ui"]["port"]
LAST   :: LIST[2]
SHARED :: shared.GREETING
NOTES  :: notes.TRIAGE
UNSET  :: env.get("HOOK_UNSET") ?? "dev-hook"
EMPTY  :: (env.get("HOOK_EMPTY")) ?? "dev-hook"
SET    :: env.get("HOOK_SET") ?? "dev-hook"
KEY    :: SITES["blog"] ?? { dir: "/srv/shop", port: 1 }
"##,
        ),
        (
            "shared/consts.afk",
            "\nGREETING :: \"#{WHO}, \\\"hi\\\"\\n\"\nWHO :: \"world\"\n",
        ),
        ("plugins/@test/notes/notes.afk", "\nTRIAGE :: 42\n"),
    ]);
    let installed = [InstalledPlugin {
        name: "@test/notes".into(),
        dir: dir.path().join("plugins/@test/notes"),
        shape: PluginShape::ConfPack,
    }];
    let vars = [("HOOK_EMPTY", ""), ("HOOK_SET", "s3cret")];
    assert_check(dir.path(), &installed, &vars, "");
    assert_text(
        &evaluated(dir.path(), &installed, &vars, "main"),
        r#"BACK [BACK] = -5m
BLOG [BLOG] = "/srv/blog"
CHECKS [CHECKS] = true
EMPTY [EMPTY] = ""
EQ [EQ] = [ true, true, true ]
KEY [KEY] = { dir: "/srv/blog", port: 8080 }
LAST [LAST] = 3
LIST [LIST] = [ 1, 2, 3 ]
LONG [LONG] = 90m
N [N] = -1998
NOTES [NOTES] = 42
PROMPT [PROMPT] = "日本語 🦀 -1998\n##{literal}"
SET [SET] = "s3cret"
SHARED [SHARED] = "world, \"hi\"\n"
SITES [SITES] = { blog: { dir: "/srv/blog", port: 8080 }, "web-ui": { dir: "/srv/ui", port: 8081 } }
TEXTS [TEXTS] = "1h30m 2s -1998 true 0ms"
UI [UI] = 8081
UNSET [UNSET] = "dev-hook"
"#,
    );
    assert_text(
        &evaluated(dir.path(), &installed, &vars, "shared"),
        r#"GREETING [shared.GREETING] = "world, \"hi\"\n"
WHO [shared.WHO] = "world"
"#,
    );
}

#[test]
fn float_constants_evaluate() {
    // A fault leaves its constant without a value; its error is
    // `constants/float_constants_evaluate_and_fault`'s.
    let dir = config_dir(&[(
        "daemon.afk",
        r##"import "std:float"

PARK_AT :: 0.92
BUDGET  :: 1_250.50
SUM     :: 0.1 + 0.2
NEG     :: -0.5 * 3.0
HALVES  :: [ 7.0 / 2.0, 1.0 / 3.0 ]
ORDER   :: [ PARK_AT >= 0.92, -0.0 == 0.0 ]
TEXT    :: "#{float.to_str(2.0)} #{float.to_str(PARK_AT)} #{float.to_str(BUDGET)} #{float.to_str(SUM)}"
E50     :: 100_000_000_000_000_000_000_000_000_000_000_000_000_000_000_000_000.0
FDIV    :: 1.0 / 0.0
NAN     :: 0.0 / 0.0
OVER    :: E50 * E50 * E50 * E50 * E50 * E50 * E50
"##,
    )]);
    assert_text(
        &evaluated(dir.path(), &[], &[], "main"),
        r#"BUDGET [BUDGET] = 1250.5
E50 [E50] = 100000000000000000000000000000000000000000000000000.0
FDIV [FDIV] = -
HALVES [HALVES] = [ 3.5, 0.3333333333333333 ]
NAN [NAN] = -
NEG [NEG] = -1.5
ORDER [ORDER] = [ true, true ]
OVER [OVER] = -
PARK_AT [PARK_AT] = 0.92
SUM [SUM] = 0.30000000000000004
TEXT [TEXT] = "2.0 0.92 1250.5 0.30000000000000004"
"#,
    );
}

#[test]
fn strings_are_built_by_interpolation_in_a_constant() {
    // A string is built with `#{…}`, which folds at load; `+` joins none (§3.2).
    let dir = config_dir(&[(
        "daemon.afk",
        r##"import "std:env"

BASE  :: "/srv/日本"
URL   :: "#{BASE}/api"
CHAIN :: "a#{BASE}#{""}🦀\n"
EMPTY :: "#{""}#{""}"
CMP   :: "a#{"b"}" == "ab"
HOST  :: "#{env.get("HOOK_SET") ?? "x"}:8080"
"##,
    )]);
    let vars = [("HOOK_SET", "s3cret")];
    assert_check(dir.path(), &[], &vars, "");
    assert_text(
        &evaluated(dir.path(), &[], &vars, "main"),
        r#"BASE [BASE] = "/srv/日本"
CHAIN [CHAIN] = "a/srv/日本🦀\n"
CMP [CMP] = true
EMPTY [EMPTY] = ""
HOST [HOST] = "s3cret:8080"
URL [URL] = "/srv/日本/api"
"#,
    );
}

#[test]
fn a_constant_that_reads_run_data_has_no_value() {
    // Run data is a slot's parameter; a constant is read at load, before any run. Its
    // errors are `constants/a_constant_holds_no_run_data`'s.
    let dir = config_dir(&[(
        "daemon.afk",
        r##"

REPO    :: "/srv/afkd"
ID      :: run.id
SCRATCH :: "#{run.scratch_dir}/x"
PATHS   :: [ REPO, run.scratch_dir ]
NESTED  :: "#{SCRATCH}/plan.md"
TURNS   :: (run.turns + 1) * 2
CLAIM   :: run.claim ?? "none"
"##,
    )]);
    // What reads a failed constant fails silently.
    assert_text(
        &evaluated(dir.path(), &[], &[], "main"),
        "CLAIM [CLAIM] = -\nID [ID] = -\nNESTED [NESTED] = -\nPATHS [PATHS] = -\nREPO [REPO] = \"/srv/afkd\"\nSCRATCH [SCRATCH] = -\nTURNS [TURNS] = -\n",
    );
}

#[test]
fn env_get_reads_set_empty_and_unset_in_a_constant() {
    // `env.get` reads when it is evaluated, which for a constant is at load: a set
    // variable is its value, an empty one `""`, an unset one `nil`, and the name may be
    // computed.
    let dir = config_dir(&[(
        "daemon.afk",
        r##"import "std:env"

PREFIX :: "AFKD_"
SET    :: env.get("AFKD_A")
EMPTY  :: env.get("AFKD_E")
UNSET  :: env.get("AFKD_U")
DEF    :: env.get("AFKD_U") ?? "d"
KEEP   :: env.get("AFKD_E") ?? "d"
NAMED  :: env.get("#{PREFIX}A")
NESTED :: env.get(env.get("AFKD_WHICH") ?? "AFKD_U") ?? "フォールバック"
SPLICE :: "[#{env.get("AFKD_A") ?? "-"}]"
"##,
    )]);
    let vars = [
        ("AFKD_A", "ウェブ ✓ 日本\nline two"),
        ("AFKD_E", ""),
        ("AFKD_WHICH", "AFKD_A"),
    ];
    assert_check(dir.path(), &[], &vars, "");
    assert_typecheck(dir.path(), &[], &vars, "");
    assert_text(
        &evaluated(dir.path(), &[], &vars, "main"),
        r#"DEF [DEF] = "d"
EMPTY [EMPTY] = ""
KEEP [KEEP] = ""
NAMED [NAMED] = "ウェブ ✓ 日本\nline two"
NESTED [NESTED] = "ウェブ ✓ 日本\nline two"
PREFIX [PREFIX] = "AFKD_"
SET [SET] = "ウェブ ✓ 日本\nline two"
SPLICE [SPLICE] = "[ウェブ ✓ 日本\nline two]"
UNSET [UNSET] = nil
"#,
    );
}

#[test]
fn a_fail_fallback_gives_the_variable_where_it_is_set() {
    // A `fail(…)` on the right of `??` runs only when the left side gives no value: a set
    // variable is the constant's value, an empty one `""`, a result's `Ok` its value, and
    // the form gives its value in a list item and an interpolation too. An unset one fails
    // that constant alone, and what reads it.
    let dir = config_dir(&[(
        "daemon.afk",
        r##"import "std:env"; import "std:int"

TOKEN  :: env.get("AFKD_TOKEN") ?? fail("AFKD_TOKEN is unset")
EMPTY  :: env.get("AFKD_EMPTY") ?? (fail("AFKD_EMPTY is unset"))
LANES  :: ok(int.from_str(env.get("AFKD_LANES") ?? "")) ?? fail("AFKD_LANES is no number")
DIRS   :: [ env.get("AFKD_DIR") ?? fail("AFKD_DIR is unset"), "/srv/日本" ]
SPLICE :: "[#{env.get("AFKD_TOKEN") ?? fail("AFKD_TOKEN is unset")}]"
READER :: "#{TOKEN} ✓"
"##,
    )]);
    let set = [
        ("AFKD_TOKEN", "トークン ✓ 日本\nline two"),
        ("AFKD_EMPTY", ""),
        ("AFKD_LANES", "3"),
        ("AFKD_DIR", "/srv/リポジトリ"),
    ];
    assert_check(dir.path(), &[], &set, "");
    assert_typecheck(dir.path(), &[], &set, "");
    assert_text(
        &evaluated(dir.path(), &[], &set, "main"),
        r#"DIRS [DIRS] = [ "/srv/リポジトリ", "/srv/日本" ]
EMPTY [EMPTY] = ""
LANES [LANES] = 3
READER [READER] = "トークン ✓ 日本\nline two ✓"
SPLICE [SPLICE] = "[トークン ✓ 日本\nline two]"
TOKEN [TOKEN] = "トークン ✓ 日本\nline two"
"#,
    );
    let unset = &set[1..];
    let out = evaluated(dir.path(), &[], unset, "main");
    for line in [
        "TOKEN [TOKEN] = -\n",
        "SPLICE [SPLICE] = -\n",
        "READER [READER] = -\n",
        "LANES [LANES] = 3\n",
        "EMPTY [EMPTY] = \"\"\n",
    ] {
        assert!(out.contains(line), "{line:?} in:\n{out}");
    }
}

#[test]
fn a_failed_constant_has_no_value() {
    // The errors are `constants/value_errors`'s.
    let dir = config_dir(&[(
        "daemon.afk",
        r#"

SITES :: { blog: "/srv/blog" }
DIV   :: 1 / 0
ADD   :: 9223372036854775807 + 1
SUB   :: -9223372036854775807 - 2
SUM   :: 2000000000000h + 2000000000000h
QUOTE :: SITES["nope"]
PORTS :: [ 1, 2, 3 ]
ONE   :: [ 1 ]
AT    :: PORTS[5]
NEG   :: ONE[-1]
AFTER :: DIV + 1
TYPE  :: "a" + 1
"#,
    )]);
    // A failed constant has no value, nor does anything that reads it.
    let out = evaluated(dir.path(), &[], &[], "main");
    assert!(out.contains("AT [AT] = -\n"), "{out}");
    assert!(out.contains("NEG [NEG] = -\n"), "{out}");
    assert!(out.contains("AFTER [AFTER] = -\n"), "{out}");
    assert!(out.contains("TYPE [TYPE] = -\n"), "{out}");
}

#[test]
fn a_proc_at_load_reads_a_std_errors_field() {
    // reference §5.2, §2.13: a std function a proc calls at load returns its error as a run's
    // call does, and the proc reads the error's message.
    let dir = config_dir(&[(
        "daemon.afk",
        r#"import "std:int"

/// Why the text is no int.
///
/// Returns the error's message.
why :: proc() -> str {
  match int.from_str("x — 日本") {
    Ok(n) => int.to_str(n)
    Err(e) => e.message
  }
}

N :: why()
"#,
    )]);
    assert_text(
        &evaluated(dir.path(), &[], &[], "main"),
        "N [N] = \"not a number\"\nwhy [why] = -\n",
    );
}

#[test]
fn a_proc_at_load_binds_the_whole_value_in_its_last_arm() {
    // reference §4.14: a last arm that is a name no enum has as a member takes what no arm
    // above it names and binds the value whole, as a run's does: a result handed on, an enum's
    // member as it is, a `mut` name the arm changes; a member's word there stays the member.
    let dir = config_dir(&[(
        "daemon.afk",
        r#"
import "std:int"

Level :: enum { Low, Medium, High }

lane :: proc(name: str) -> result[int, str] {
  if name == "ops" {
    return Ok(1)
  }
  Err("no lane — 日本")
}

relay :: proc(name: str) -> result[int, str] {
  match lane(name) {
    Ok(n) => Ok(n + 10)
    e => e
  }
}

show :: proc(r: result[int, str]) -> str {
  match r {
    Ok(n) => "ok #{int.to_str(n)}"
    Err(why) => "err #{why}"
  }
}

word :: proc(level: Level) -> str {
  match level {
    Low => "low"
    Medium => "medium"
    High => "high"
  }
}

keep :: proc(level: Level) -> Level {
  match level {
    Low => Medium
    other => other
  }
}

settle :: proc(level: Level) -> Level {
  match level {
    Low => Low
    mut other => {
      other = Low
      other
    }
  }
}

Ok_Lane  :: show(relay("ops"))
Err_Lane :: show(relay("web"))
Kept     :: word(keep(High))
Moved    :: word(settle(High))
"#,
    )]);
    let out = evaluated(dir.path(), &[], &[], "main");
    assert!(out.contains("Ok_Lane [Ok_Lane] = \"ok 11\"\n"), "{out}");
    assert!(
        out.contains("Err_Lane [Err_Lane] = \"err no lane — 日本\"\n"),
        "{out}"
    );
    assert!(out.contains("Kept [Kept] = \"high\"\n"), "{out}");
    assert!(out.contains("Moved [Moved] = \"low\"\n"), "{out}");
}

#[test]
fn a_proc_at_load_changes_the_variable_it_is_passed_mut() {
    // reference §5.2, §6.2: a proc a constant calls at load changes what its `mut` parameter
    // is passed, a local, a field of it and an item of another, as a run's call does, and the
    // constant is what the caller holds once they return.
    let dir = config_dir(&[(
        "daemon.afk",
        r#"
import "std:int"
import "std:list"

Card :: struct { id: str, labels: list[str] }

push :: proc(mut xs: list[str], x: str) {
  xs = list.concat(xs, [ x ])
}

retitle :: proc(mut card: Card, id: str) {
  card.id = id
}

mark :: proc(mut seen: map[str, int], key: str) {
  seen[key] = 7
}

built :: proc() -> list[str] {
  mut card := Card{ id: "c-1", labels: [ ] }
  push(mut card.labels, "日本 ✓")
  retitle(mut card, "c-2")
  mut seen := { a: 1 }
  mark(mut seen, "ünï")
  mut grid := [ [ "x" ], [ "y" ] ]
  push(mut grid[1], "z")
  [ card.id, card.labels[0], int.to_str(seen["ünï"] ?? 0), int.to_str(len(grid[1])) ]
}

CHANGED :: built()
"#,
    )]);
    assert_check(dir.path(), &[], &[], "");
    let out = evaluated(dir.path(), &[], &[], "main");
    assert!(
        out.contains("CHANGED [CHANGED] = [ \"c-2\", \"日本 ✓\", \"7\", \"2\" ]\n"),
        "{out}"
    );
}

#[test]
fn a_parenthesized_constant_read_folds_in_a_constant() {
    // A parenthesized read off a constant is a `str?`, as every map read is, so each takes a
    // fallback, and folds at load to the key's value.
    let dir = config_dir(&[(
        "daemon.afk",
        r#"
SITES :: { blog: "/srv/日本 blog", "web-ui": "/srv/ui" }
DIR :: (SITES)["blog"] ?? "none"
WEB :: ((SITES))[("web-ui")] ?? "none"

need :: proc(s: str) {
  $ echo #{s}
}

go :: proc() {
  need(DIR)
  need(WEB)
}
"#,
    )]);
    assert_typecheck(dir.path(), &[], &[], "");
    assert_text(
        &evaluated(dir.path(), &[], &[], "main"),
        r#"DIR [DIR] = "/srv/日本 blog"
SITES [SITES] = { blog: "/srv/日本 blog", "web-ui": "/srv/ui" }
WEB [WEB] = "/srv/ui"
go [go] = -
need [need] = -
"#,
    );
}

#[test]
fn env_empty_is_the_empty_string() {
    // Only an unset variable is absent: an empty one is a value, so `??` keeps it.
    let dir = config_dir(&[(
        "daemon.afk",
        r#"import "std:env"

EMPTY   :: env.get("EMPTY_VAR")
FALLS   :: env.get("EMPTY_VAR") ?? "x"
UNSET   :: env.get("UNSET_VAR") ?? "x"
CHAINED :: env.get("UNSET_VAR") ?? env.get("EMPTY_VAR") ?? "x"
WRAPPED :: "[#{env.get("EMPTY_VAR") ?? "-"}] 挨拶 ✓"
"#,
    )]);
    let vars = [("EMPTY_VAR", "")];
    assert_check(dir.path(), &[], &vars, "");
    assert_text(
        &evaluated(dir.path(), &[], &vars, "main"),
        r#"CHAINED [CHAINED] = ""
EMPTY [EMPTY] = ""
FALLS [FALLS] = ""
UNSET [UNSET] = "x"
WRAPPED [WRAPPED] = "[] 挨拶 ✓"
"#,
    );
}

#[test]
fn a_computed_key_may_be_nil_in_a_constant() {
    // A computed key reads `nil` when it is missing. A literal one is checked at load:
    // `constants/a_missing_literal_key_is_a_load_error_beside_a_fallback`.
    let dir = config_dir(&[(
        "daemon.afk",
        r#"

SITES :: { blog: "/srv/日本 blog" }
BLOG  :: "blog"
SHOP  :: "shop"
HERE  :: SITES[BLOG] ?? "/srv/none"
NONE  :: SITES[SHOP] ?? "/srv/none"
"#,
    )]);
    assert_check(dir.path(), &[], &[], "");
    assert_text(
        &evaluated(dir.path(), &[], &[], "main"),
        r#"BLOG [BLOG] = "blog"
HERE [HERE] = "/srv/日本 blog"
NONE [NONE] = "/srv/none"
SHOP [SHOP] = "shop"
SITES [SITES] = { blog: "/srv/日本 blog" }
"#,
    );
}

#[test]
fn compound_durations_are_the_sum_of_their_parts() {
    // A compound is its parts added up, so it compares, sums and is written as text by
    // `duration.to_str` as the one-unit literal of the same length is; that writes two
    // units, rounded.
    let dir = config_dir(&[(
        "daemon.afk",
        r##"import "std:duration"

EQ   :: [ 1h30m == 90m, 7d == 168h, 1s500ms == 1500ms, 2d12h == 60h, 1h90m == 150m ]
LESS :: 1h30m < 2h
SUM  :: 1h30m + 30m
TEXT :: "#{duration.to_str(2d12h)} #{duration.to_str(1h90m)} #{duration.to_str(1s500ms)}"
"##,
    )]);
    assert_check(dir.path(), &[], &[], "");
    assert_text(
        &evaluated(dir.path(), &[], &[], "main"),
        r#"EQ [EQ] = [ true, true, true, true, true ]
LESS [LESS] = true
SUM [SUM] = 2h
TEXT [TEXT] = "2d12h 2h30m 2s"
"#,
    );
}

#[test]
fn a_struct_constant_field_written_as_a_list_keeps_it_and_a_lone_item_is_a_list_of_it() {
    // A lone value of a list field is the list of it, and a value that already is a
    // list is that list (§4.3, §5.11), at every level of a nested list type: a
    // `list[list[int]]` field written as a constant once came back a level deeper than
    // its type, and a four-deep one three levels deeper.
    let main = r#"
import "std:list"

A2   :: [ [ 1, 2 ], [ ] ]
A4   :: [ [ [ [ 1 ] ], [ ] ], [ ] ]
TAGS :: [ "日本 ✓", "b" ]
SUMMED :: list.concat(A2, [ [ 3 ] ])

Batch :: struct {
  pairs:   list[list[int]],
  maybe:   list[list[int]]?,
  summed:  list[list[int]],
  deep:    list[list[list[list[int]]]],
  wrapped: list[list[int]],
  one:     list[str],
  names:   list[str],
}

BIG :: Batch {
  pairs   A2
  maybe   A2
  summed  SUMMED
  deep    A4
  wrapped [ 1 ]
  one     "日本 ✓"
  names   TAGS
}

P :: BIG.pairs
M :: BIG.maybe
S :: BIG.summed
D :: BIG.deep
W :: BIG.wrapped
O :: BIG.one
N :: BIG.names
"#;
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afk".into(), main.into())]);
    assert_text(&diagnostics, "");
    assert_eq!(value_of(&values, "A2"), "[ [ 1, 2 ], [ ] ]");
    assert_eq!(value_of(&values, "P"), value_of(&values, "A2"));
    assert_eq!(value_of(&values, "M"), value_of(&values, "A2"));
    assert_eq!(value_of(&values, "S"), "[ [ 1, 2 ], [ ], [ 3 ] ]");
    assert_eq!(value_of(&values, "D"), value_of(&values, "A4"));
    assert_eq!(value_of(&values, "W"), "[ [ 1 ] ]");
    assert_eq!(value_of(&values, "O"), r#"[ "日本 ✓" ]"#);
    assert_eq!(value_of(&values, "N"), value_of(&values, "TAGS"));
}

#[test]
fn an_optional_list_or_map_field_written_nil_is_nil_and_a_lone_value_is_still_a_list() {
    // `nil` may be written for a `T?` field (§5.11), a `list[T]?` or `map[K, T]?` one
    // included, and so may a value that may be `nil`: the field is then `nil`. These
    // were refused as "expected list[int], found nil", and the evaluator made a list of
    // the `nil`. Any other lone value is still the list of it (§4.3), and an item of
    // a `list[list[int]?]` may be `nil` alike.
    let dir = config_dir(&[(
        "daemon.afk",
        r#"import "std:env"

TAGS  :: [ "日本 ✓", "b" ]
SET   :: env.get("LANG_SET")
UNSET :: env.get("LANG_UNSET")

Color :: enum { Red, Green }

Batch :: struct {
  items:  list[int]?,
  labels: map[str, str]?,
  hues:   list[Color]?,
  paren:  list[int]?,
  one:    list[str]?,
  names:  list[str]?,
  set:    list[str]?,
  unset:  list[str]?,
  rows:   list[list[int]?],
  left:   list[int]?,
}

BIG :: Batch {
  items  nil
  labels nil
  hues   nil
  paren  (nil)
  one    "日本 ✓"
  names  TAGS
  set    SET
  unset  UNSET
  rows   [ nil, [ 1 ] ]
}

I :: BIG.items
L :: BIG.labels
H :: BIG.hues
P :: BIG.paren
O :: BIG.one
N :: BIG.names
S :: BIG.set
U :: BIG.unset
R :: BIG.rows
F :: BIG.left
"#,
    )]);
    let vars = [("LANG_SET", "set ✓")];
    assert_typecheck(dir.path(), &[], &vars, "");
    let values = evaluated(dir.path(), &[], &vars, "main");
    for name in ["I", "L", "H", "P", "U", "F"] {
        assert_eq!(value_of(&values, name), "nil", "{name}");
    }
    assert_eq!(value_of(&values, "O"), r#"[ "日本 ✓" ]"#);
    assert_eq!(value_of(&values, "TAGS"), r#"[ "日本 ✓", "b" ]"#);
    assert_eq!(value_of(&values, "N"), value_of(&values, "TAGS"));
    assert_eq!(value_of(&values, "S"), r#"[ "set ✓" ]"#);
    assert_eq!(value_of(&values, "R"), "[ nil, [ 1 ] ]");
}

#[test]
fn an_optional_enum_field_written_nil_is_nil_and_a_word_is_still_a_member() {
    // `nil` may be written for an enum `E?` field (§5.11), and for an `E?` item of a list
    // or value of a map: the field or item is then `nil`. These were refused as "nil has no type
    // here" and "hue takes a bare word". A bare word is still the member, a lone one into
    // a `list[E?]` still the list of it (§4.3), and an unknown word one error with its
    // did-you-mean, as for an `E` field.
    let dir = config_dir(&[(
        "daemon.afk",
        r"
Color :: enum { Red, Green }

Batch :: struct {
  hue:   Color?,
  tint:  Color?,
  paren: Color?,
  left:  Color?,
  order: list[Color?],
  one:   list[Color?],
  by:    map[str, Color?],
}

BIG :: Batch {
  hue   nil
  tint  Red
  paren (nil)
  order [ nil, Green ]
  one   Red
  by    { a: nil }
}

H   :: BIG.hue
T   :: BIG.tint
P   :: BIG.paren
L   :: BIG.left
O   :: BIG.order
ONE :: BIG.one
B   :: BIG.by
",
    )]);
    assert_typecheck(dir.path(), &[], &[], "");
    let values = evaluated(dir.path(), &[], &[], "main");
    for name in ["H", "P", "L"] {
        assert_eq!(value_of(&values, name), "nil", "{name}");
    }
    assert_eq!(value_of(&values, "T"), r#""Red""#);
    assert_eq!(value_of(&values, "O"), r#"[ nil, "Green" ]"#);
    assert_eq!(value_of(&values, "ONE"), r#"[ "Red" ]"#);
    assert_eq!(value_of(&values, "B"), "{ a: nil }");

    let dir = config_dir(&[(
        "daemon.afk",
        r"
Color :: enum { Red, Green }

Batch :: struct {
  hue:    Color?,
  pinned: Color,
}

BIG :: Batch {
  hue    Redd
  pinned Redd
}
",
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afk:10:10: error: hue has no value "Redd"
  hue    Redd
         ^^^^
  hint: did you mean "Red"?
  note: hue takes Red or Green
daemon.afk:11:10: error: pinned has no value "Redd"
  pinned Redd
         ^^^^
  hint: did you mean "Red"?
  note: pinned takes Red or Green
"#,
    );
}

#[test]
fn a_map_field_of_a_user_enum_takes_its_members_bare_and_an_unknown_word_once() {
    // An entry value of a map that is a setting's whole value takes a bare enum word as a
    // list item does (§4.3, §5.11), a `map[str, E?]`'s `nil` and a `map[str, E]?`'s members
    // included. Every member was refused as `unknown name "Red"`, by the resolver and
    // again by the evaluator. An unknown word is one error with its did-you-mean, as for
    // an `E` field.
    let dir = config_dir(&[(
        "daemon.afk",
        r"
Color :: enum { Red, Green }

Batch :: struct {
  by:  map[str, Color],
  opt: map[str, Color?],
  may: map[str, Color]?,
}

BIG :: Batch {
  by  { a: Red, b: Green }
  opt { a: nil, b: Green }
  may { a: Red }
}

B :: BIG.by
O :: BIG.opt
M :: BIG.may
",
    )]);
    assert_typecheck(dir.path(), &[], &[], "");
    let values = evaluated(dir.path(), &[], &[], "main");
    assert_eq!(value_of(&values, "B"), r#"{ a: "Red", b: "Green" }"#);
    assert_eq!(value_of(&values, "O"), r#"{ a: nil, b: "Green" }"#);
    assert_eq!(value_of(&values, "M"), r#"{ a: "Red" }"#);

    let dir = config_dir(&[(
        "daemon.afk",
        r"
Color :: enum { Red, Green }

Batch :: struct {
  by:  map[str, Color],
  opt: map[str, Color?],
  may: map[str, Color]?,
}

BIG :: Batch {
  by  { a: Redd }
  opt { a: Gren }
  may { a: Redd }
}
",
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afk:11:12: error: by has no value "Redd"
  by  { a: Redd }
           ^^^^
  hint: did you mean "Red"?
  note: by takes Red or Green
daemon.afk:12:12: error: opt has no value "Gren"
  opt { a: Gren }
           ^^^^
  hint: did you mean "Green"?
  note: opt takes Red or Green
daemon.afk:13:12: error: may has no value "Redd"
  may { a: Redd }
           ^^^^
  hint: did you mean "Red"?
  note: may takes Red or Green
"#,
    );
}

#[test]
fn a_bare_word_is_its_member_whole_as_a_list_item_and_as_a_map_entry() {
    // A bare word is the member it names (§4.3, §5.2): as a whole value, as an item of a list,
    // and as the value of a map entry, an optional item's and an optional map's included, its
    // key quoted or not.
    let dir = config_dir(&[(
        "daemon.afk",
        r#"
Color :: enum { Red, Green }

Batch :: struct {
  one:  Color,
  days: list[Color],
  dot:  map[str, Color],
  opt:  map[str, Color?],
  may:  map[str, Color]?,
  q:    map[str, Color],
}

BIG :: Batch {
  one  Red
  days Red, Green
  dot  { a: Green, b: Red }
  opt  { a: Green }
  may  { a: Red }
  q    { "x-y — 日本": Red }
}

ONE  :: BIG.one
DAYS :: BIG.days
DOT  :: BIG.dot
OPT  :: BIG.opt
MAY  :: BIG.may
Q    :: BIG.q
"#,
    )]);
    assert_typecheck(dir.path(), &[], &[], "");
    let values = evaluated(dir.path(), &[], &[], "main");
    for (name, value) in [
        ("ONE", r#""Red""#),
        ("DAYS", r#"[ "Red", "Green" ]"#),
        ("DOT", r#"{ a: "Green", b: "Red" }"#),
        ("OPT", r#"{ a: "Green" }"#),
        ("MAY", r#"{ a: "Red" }"#),
        ("Q", r#"{ "x-y — 日本": "Red" }"#),
    ] {
        assert_eq!(value_of(&values, name), value, "{name}");
    }
}

#[test]
fn only_an_enum_of_plain_members_hints_its_members_under_a_mismatch() {
    // A value of another type where a member goes is the mismatch, hinted with the members a
    // setting writes bare only where the enum's members carry nothing (§5.2). A field of an
    // enum with a member that carries values is typed as code types it, so its mismatch,
    // through a constant or written in place, has no such hint.
    let dir = config_dir(&[(
        "daemon.afk",
        r"
Stage :: enum { Canary, Stable }
Build :: enum { Queued, Running(int) }

Target :: struct {
  stage: Stage,
  state: Build,
}

THREE :: 3

ONE :: Target {
  stage 3
  state THREE
}

TWO :: Target {
  stage Canary
  state 3
}
",
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afk:13:9: error: expected Stage, found int
  stage 3
        ^
  note: setting "stage" takes a Stage
  hint: write one of Canary or Stable
daemon.afk:14:9: error: expected Build, found int
  state THREE
        ^^^^^
  note: setting "state" takes a Build
  note: "THREE" is an int, declared here (daemon.afk:10)
daemon.afk:19:9: error: expected Build, found int
  state 3
        ^
  note: setting "state" takes a Build
"#,
    );
}

#[test]
fn an_unknown_word_in_a_map_entry_is_hinted_as_the_entry_and_elsewhere_as_the_key() {
    // A word a setting does not take, with no near member, is one error
    // whose hint writes one it does take (§4.3, §5.2): for an entry value of a map, the entry
    // with its key as written, `such as a: Red`, since the setting's key would write a word
    // where a map is expected; for a whole value and a list item, the key, `such as one Red`.
    let dir = config_dir(&[(
        "daemon.afk",
        r#"
Color :: enum { Red, Green }

Batch :: struct {
  one:  Color,
  days: list[Color],
  bad:  map[str, Color],
  dot:  map[str, Color],
  opt:  map[str, Color?],
  may:  map[str, Color]?,
  q:    map[str, Color],
}

BIG :: Batch {
  one  Blue
  days Blue, Green
  bad  { a: Blue }
  dot  { a: Green, b: Blue }
  opt  { a: Blue }
  may  { a: Blue }
  q    { "x-y": Blue }
}
"#,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afk:15:8: error: one has no value "Blue"
  one  Blue
       ^^^^
  hint: write one of its words, such as one Red
  note: one takes Red or Green
daemon.afk:16:8: error: days has no value "Blue"
  days Blue, Green
       ^^^^
  hint: write one of its words, such as days Red
  note: days takes Red or Green
daemon.afk:17:13: error: bad has no value "Blue"
  bad  { a: Blue }
            ^^^^
  hint: write one of its words, such as a: Red
  note: bad takes Red or Green
daemon.afk:18:23: error: dot has no value "Blue"
  dot  { a: Green, b: Blue }
                      ^^^^
  hint: write one of its words, such as b: Red
  note: dot takes Red or Green
daemon.afk:19:13: error: opt has no value "Blue"
  opt  { a: Blue }
            ^^^^
  hint: write one of its words, such as a: Red
  note: opt takes Red or Green
daemon.afk:20:13: error: may has no value "Blue"
  may  { a: Blue }
            ^^^^
  hint: write one of its words, such as a: Red
  note: may takes Red or Green
daemon.afk:21:17: error: q has no value "Blue"
  q    { "x-y": Blue }
                ^^^^
  hint: write one of its words, such as "x-y": Red
  note: q takes Red or Green
"#,
    );
}

#[test]
fn a_struct_constant_set_in_full_holds_what_its_bare_words_hold() {
    // One struct filled three ways (§4.3, §5.2, §5.11): `BARE` with each member as its word,
    // `FULL` as `Stage.member`, and `NAMED` through constants. Each field of the last two
    // holds what `BARE`'s does.
    const FIELDS: [&str; 11] = [
        "stage", "hue", "order", "one", "by", "repo", "note", "retries", "wait", "name", "tags",
    ];
    const SPELLINGS: [&str; 2] = ["FULL", "NAMED"];
    let mut src = r#"
Stage :: enum { Canary, Stable }

Repo :: struct {
  name:  str,
  stage: Stage,
}

Target :: struct {
  stage:   Stage,
  hue:     Stage?,
  order:   list[Stage],
  one:     list[Stage],
  by:      map[str, Stage],
  repo:    Repo,
  note:    str?,
  retries: int,
  wait:    duration,
  name:    str,
  tags:    list[str],
}

LIVE     :: Stage.Canary
LANES    :: [ Stage.Canary, Stage.Stable ]
BY       :: { web: Stage.Canary, "docs — 日本": Stage.Stable }
WEB_REPO :: Repo {
  name  "web — ウェブ"
  stage Canary
}
NOTE     :: "note — 日本"
RETRIES  :: 3
WAIT     :: 5m
NAME     :: "名前 ✓"
TAGS     :: [ "a — α", "b" ]

BARE :: Target {
  stage   Canary
  hue     Canary
  order   Canary, Stable
  one     Canary
  by      { web: Canary, "docs — 日本": Stable }
  repo    Repo{ name: "web — ウェブ", stage: Canary }
  note    "note — 日本"
  retries 3
  wait    5m
  name    "名前 ✓"
  tags    "a — α", "b"
}

FULL :: Target {
  stage   Stage.Canary
  hue     Stage.Canary
  order   [ Stage.Canary, Stage.Stable ]
  one     Stage.Canary
  by      { web: Stage.Canary, "docs — 日本": Stage.Stable }
  repo    WEB_REPO
  note    NOTE
  retries RETRIES
  wait    WAIT
  name    NAME
  tags    TAGS
}

NAMED :: Target {
  stage   LIVE
  hue     LIVE
  order   LANES
  one     LIVE
  by      BY
  repo    WEB_REPO
  note    NOTE
  retries RETRIES
  wait    WAIT
  name    NAME
  tags    TAGS
}
"#
    .to_owned();
    for constant_of in ["BARE"].iter().chain(&SPELLINGS) {
        for field in FIELDS {
            let constant = format!("{constant_of}_{field}").to_uppercase();
            let _ = writeln!(src, "{constant} :: {constant_of}.{field}");
        }
    }
    let dir = config_dir(&[("daemon.afk", src.as_str())]);
    assert_typecheck(dir.path(), &[], &[], "");
    let values = evaluated(dir.path(), &[], &[], "main");
    assert_eq!(value_of(&values, "BARE_STAGE"), r#""Canary""#);
    assert_eq!(value_of(&values, "BARE_ORDER"), r#"[ "Canary", "Stable" ]"#);
    assert_eq!(value_of(&values, "BARE_ONE"), r#"[ "Canary" ]"#);
    for field in FIELDS {
        let bare = value_of(&values, &format!("BARE_{}", field.to_uppercase()));
        assert_ne!(bare, "-", "BARE.{field} has a value");
        for constant_of in SPELLINGS {
            let constant = format!("{constant_of}_{field}").to_uppercase();
            assert_eq!(
                value_of(&values, &constant),
                bare,
                "{constant_of}.{field} holds what BARE.{field} holds"
            );
        }
    }
}

#[test]
fn a_field_typed_with_a_plugins_enum_holds_its_bare_word_as_the_member() {
    // A field of a provider plugin's enum takes its members bare as a field of a config's own
    // enum does (§4.3, §16.3): the enum written as the type, through an alias, as a list's item,
    // lone or not, as a map's value and as an optional, and a `name := default` field whose
    // default is the enum's member or a list of one. `BARE` holds each member's name, `FULL`
    // holds what `BARE` does, and a misspelt word is the checker's one error per key.
    const FIELDS: [&str; 8] = [
        "prio", "ranks", "one", "by", "maybe", "alias", "floor", "lanes",
    ];
    const SPELLINGS: [&str; 1] = ["FULL"];
    const DECLARED: &str = r#"import "@test/tracker"

Rank :: tracker.Priority

Target :: struct {
  prio:  tracker.Priority,
  ranks: list[tracker.Priority],
  one:   list[tracker.Priority],
  by:    map[str, tracker.Priority],
  maybe: tracker.Priority?,
  alias: Rank,
  floor := tracker.Priority.Normal,
  lanes := [ tracker.Priority.Normal ],
}
"#;
    let mut src = DECLARED.to_owned()
        + r#"
BARE :: Target {
  prio  High
  ranks Urgent, Low
  one   High
  by    { web: Normal, "docs — 日本": Low }
  maybe Urgent
  alias High
  floor Low
  lanes Urgent, Low
}

FULL :: Target {
  prio  tracker.Priority.High
  ranks [ tracker.Priority.Urgent, tracker.Priority.Low ]
  one   [ tracker.Priority.High ]
  by    { web: tracker.Priority.Normal, "docs — 日本": tracker.Priority.Low }
  maybe tracker.Priority.Urgent
  alias Rank.High
  floor tracker.Priority.Low
  lanes [ tracker.Priority.Urgent, tracker.Priority.Low ]
}

"#;
    for constant_of in ["BARE"].iter().chain(&SPELLINGS) {
        for field in FIELDS {
            let constant = format!("{constant_of}_{field}").to_uppercase();
            let _ = writeln!(src, "{constant} :: {constant_of}.{field}");
        }
    }
    let dir = config_dir(&[("daemon.afk", src.as_str())]);
    let installed = [provider(dir.path(), "@test/tracker")];
    assert_typecheck(dir.path(), &installed, &[], "");
    let values = evaluated(dir.path(), &installed, &[], "main");
    for (field, member) in [
        ("prio", r#""High""#),
        ("ranks", r#"[ "Urgent", "Low" ]"#),
        ("one", r#"[ "High" ]"#),
        ("by", r#"{ "docs — 日本": "Low", web: "Normal" }"#),
        ("maybe", r#""Urgent""#),
        ("alias", r#""High""#),
        ("floor", r#""Low""#),
        ("lanes", r#"[ "Urgent", "Low" ]"#),
    ] {
        let constant = format!("BARE_{}", field.to_uppercase());
        assert_eq!(
            value_of(&values, &constant),
            member,
            "BARE.{field} holds the member's name"
        );
    }
    for field in FIELDS {
        let bare = value_of(&values, &format!("BARE_{}", field.to_uppercase()));
        for constant_of in SPELLINGS {
            let constant = format!("{constant_of}_{field}").to_uppercase();
            assert_eq!(
                value_of(&values, &constant),
                bare,
                "{constant_of}.{field} holds what BARE.{field} holds"
            );
        }
    }

    let src = DECLARED.to_owned()
        + r"
BAD :: Target {
  prio  Hgh
  ranks High, Lw
  one   Hgh
  by    { web: Urgnt }
  maybe Nrmal
  alias Hig
  floor Lw
  lanes Urgnt
}
";
    let dir = config_dir(&[("daemon.afk", src.as_str())]);
    let installed = [provider(dir.path(), "@test/tracker")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r#"daemon.afk:17:9: error: prio has no value "Hgh"
  prio  Hgh
        ^^^
  hint: did you mean "High"?
  note: prio takes Urgent, High, Normal or Low
daemon.afk:18:15: error: ranks has no value "Lw"
  ranks High, Lw
              ^^
  hint: did you mean "Low"?
  note: ranks takes Urgent, High, Normal or Low
daemon.afk:19:9: error: one has no value "Hgh"
  one   Hgh
        ^^^
  hint: did you mean "High"?
  note: one takes Urgent, High, Normal or Low
daemon.afk:20:16: error: by has no value "Urgnt"
  by    { web: Urgnt }
               ^^^^^
  hint: did you mean "Urgent"?
  note: by takes Urgent, High, Normal or Low
daemon.afk:21:9: error: maybe has no value "Nrmal"
  maybe Nrmal
        ^^^^^
  hint: did you mean "Normal"?
  note: maybe takes Urgent, High, Normal or Low
daemon.afk:22:9: error: alias has no value "Hig"
  alias Hig
        ^^^
  hint: did you mean "High"?
  note: alias takes Urgent, High, Normal or Low
daemon.afk:23:9: error: floor has no value "Lw"
  floor Lw
        ^^
  hint: did you mean "Low"?
  note: floor takes Urgent, High, Normal or Low
daemon.afk:24:9: error: lanes has no value "Urgnt"
  lanes Urgnt
        ^^^^^
  hint: did you mean "Urgent"?
  note: lanes takes Urgent, High, Normal or Low
"#,
    );
}

/// `files`' config loaded, resolved and checked on a 2 MiB thread, the default for a
/// spawned one: every diagnostic, then the values of main's top-level names.
fn on_a_2_mib_thread(files: Vec<(String, String)>) -> (String, String) {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let files: Vec<(&str, &str)> = files
                .iter()
                .map(|(p, t)| (p.as_str(), t.as_str()))
                .collect();
            let dir = config_dir(&files);
            let program = load_dir(dir.path(), &[]);
            let env = env_of(&[]);
            let resolved = resolve(&program, &with_env(&[], &env));
            let diagnostics = typecheck(dir.path(), &[], &[]);
            (diagnostics, values(&resolved, "main"))
        })
        .expect("spawn the loading thread")
        .join()
        .expect("the load stayed inside its stack")
}

/// `n` constants `{name}0` to `{name}{n}`, each but the last one more than the next,
/// the last 0, one per line, each line led by `lead`.
fn chain(name: &str, n: usize, lead: &str) -> String {
    let links: String = (0..n).fold(String::new(), |mut out, i| {
        let _ = writeln!(out, "{lead}{name}{i} :: {name}{} + 1", i + 1);
        out
    });
    links + &format!("{lead}{name}{n} :: 0\n")
}

#[test]
fn a_constant_chain_of_10000_links_evaluates_and_types_on_a_2_mib_thread() {
    // Neither the evaluator nor the checker spends a native frame per link: at a frame
    // per link, 10,000 links took about 200 MiB of stack. The chain is read through
    // each path a constant forces another by: a top-level name, a package's member, a
    // local constant, and a struct field's default.
    let n = 10_000;
    // Locals resolve by a scan of their block, so 1,000 of them, which natively took
    // about 8 MiB of stack, keep the test quick and still prove it.
    let locals = 1_000;
    let main = format!(
        "import \"other\"\nimport \"std:env\"; import \"std:int\"\n\n{}X :: other.D0\nY :: [ X, C0 ]\n\nSized :: struct {{\n  \
         size: int = C0,\n}}\n\nSTANDARD :: Sized {{ }}\nZ :: STANDARD.size\n\n\
         p :: proc() -> str {{\n{}  PROBE :: env.get(\"AFKD_UNSET\") ?? fail(\"#{{int.to_str(L0)}}\")\n  return PROBE\n}}\n",
        chain("C", n, ""),
        chain("L", locals, "  ")
    );
    let other = format!("\n{}", chain("D", n, ""));
    let (diagnostics, values) = on_a_2_mib_thread(vec![
        ("daemon.afk".into(), main),
        ("other/chain.afk".into(), other),
    ]);
    // The proc holding the local chain runs past 100 lines, a `too-many-lines` finding, and
    // the local chain's value shows in the one error, a probe's.
    let proc_line = n + 15;
    let proc_lines = locals + 3;
    let probe = n + 17 + locals;
    assert_text(
        &diagnostics,
        &format!(
            "daemon.afk:{proc_line}:1: warning: `p` is {proc_lines} lines long, and a proc reads \
             best at 100 or fewer\np :: proc() -> str {{\n^\n  hint: split it into procs that \
             each do one step\n\
             daemon.afk:{probe}:37: error: failed at load: 1000\n  \
             PROBE :: env.get(\"AFKD_UNSET\") ?? fail(\"#{{int.to_str(L0)}}\")\n                                    \
             ^^^^^^^^^^^^^^^^^^^^^^^^^\n  hint: the fail(…) after ?? runs when the left side is nil at \
             load; set what the left side reads, or give ?? a value to fall back on\n"
        ),
    );
    let values: Vec<&str> = values
        .lines()
        .filter(|line| !line.starts_with('C') || line.starts_with("C0 "))
        .collect();
    assert_eq!(
        values,
        [
            "C0 [C0] = 10000",
            "STANDARD [STANDARD] = Sized{ size: 10000 }",
            "Sized [Sized] = -",
            "X [X] = 10000",
            "Y [Y] = [ 10000, 10000 ]",
            "Z [Z] = 10000",
            "p [p] = -",
        ]
    );
}

#[test]
fn a_constant_cycle_of_1000_is_one_error_naming_every_link() {
    // The work stack holds the chain being forced, so the link that closes the cycle
    // finds it whole, as one error at the first link's name.
    let n = 1_000;
    let main: String = (0..n).fold(String::new(), |mut out, i| {
        let _ = writeln!(out, "C{i} :: C{} + 1", (i + 1) % n);
        out
    });
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afk".into(), main)]);
    let path: Vec<String> = (0..n).chain([0]).map(|i| format!("C{i}")).collect();
    assert_eq!(diagnostics.matches("error:").count(), 1, "{diagnostics}");
    let first = diagnostics.lines().next().unwrap();
    assert_eq!(
        first,
        format!(
            "daemon.afk:1:1: error: constant cycle: {}",
            path.join(" -> ")
        )
    );
    // No link has a value.
    assert_eq!(values.lines().count(), n);
    assert!(values.lines().all(|line| line.ends_with("= -")), "{values}");
}

/// A constant `X` calling `p0`, and procs `p0` to `p{n}`, each but the last returning
/// one more than the next, the last with the statements `leaf` and then 0.
fn proc_chain(n: usize, leaf: &str) -> String {
    let links = (0..n).fold("X :: p0()\n".to_owned(), |mut out, i| {
        let _ = write!(out, "\np{i} :: proc() -> int {{\n  p{}() + 1\n}}\n", i + 1);
        out
    });
    links + &format!("\np{n} :: proc() -> int {{\n{leaf}  0\n}}\n")
}

#[test]
fn a_chain_of_procs_called_at_load_nests_at_most_256_deep() {
    // A call at load nests its calls, statements and expressions at most 256 deep
    // (§5.2): 300 procs, each calling the next, are one error at the call, and the load
    // stays inside a spawned thread's stack.
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afk".into(), proc_chain(300, ""))]);
    assert_eq!(diagnostics.matches("error:").count(), 1, "{diagnostics}");
    assert_eq!(
        diagnostics.lines().next(),
        Some("daemon.afk:1:6: error: p0() nests deeper than 256 at load"),
        "{diagnostics}"
    );
    assert!(values.lines().any(|line| line == "X [X] = -"), "{values}");

    // What a proc reaches is found on a work stack, so a chain of 10,000 procs is
    // scanned to the `sh` at its end in constant stack, and the error names every link.
    let n = 10_000;
    let leaf = "  r := ok(sh(\"uname -n\")) ?? fail(\"uname failed\")\n  $ echo #{r.stdout}\n";
    let (diagnostics, _) = on_a_2_mib_thread(vec![("daemon.afk".into(), proc_chain(n, leaf))]);
    let through: Vec<String> = (0..=n).map(|i| format!("p{i}")).collect();
    assert_eq!(
        diagnostics.lines().next(),
        Some(
            format!(
                "daemon.afk:1:6: error: p0() cannot run at load: it reaches sh at daemon.afk:{}, \
                 through {}",
                4 * n + 4,
                through.join(" -> ")
            )
            .as_str()
        )
    );
    assert_eq!(diagnostics.matches("error:").count(), 1, "{diagnostics}");
}

/// Constants `C0` to `C{n}`, one per line from line 1, each but the last calling a proc
/// `p{i}` that returns one more than the next constant, and the last `leaf`; the procs
/// follow.
fn constants_through_procs(n: usize, leaf: &str) -> String {
    let mut text: String = (0..n).fold(String::new(), |mut out, i| {
        let _ = writeln!(out, "C{i} :: p{i}()");
        out
    });
    let _ = writeln!(text, "C{n} :: {leaf}");
    for i in 0..n {
        let _ = write!(text, "\np{i} :: proc() -> int {{\n  C{} + 1\n}}\n", i + 1);
    }
    text
}

#[test]
fn a_chain_of_constants_through_procs_loads_in_constant_stack() {
    // What a called proc reads is evaluated before the constant that calls it, on the
    // work stack, so 10,000 constants that each call a proc reading the next load inside
    // a spawned thread's stack.
    let n = 10_000;
    let (diagnostics, values) =
        on_a_2_mib_thread(vec![("daemon.afk".into(), constants_through_procs(n, "0"))]);
    assert_eq!(diagnostics, "", "{diagnostics}");
    assert!(
        values.lines().any(|line| line == format!("C0 [C0] = {n}")),
        "{values}"
    );

    // Closed into a cycle, it is one error naming every constant and every proc.
    let (diagnostics, values) = on_a_2_mib_thread(vec![(
        "daemon.afk".into(),
        constants_through_procs(n, "C0"),
    )]);
    assert_eq!(diagnostics.matches("error:").count(), 1, "{diagnostics}");
    let path: Vec<String> = (0..n)
        .flat_map(|i| [format!("C{i}"), format!("p{i}")])
        .chain([format!("C{n}"), "C0".to_owned()])
        .collect();
    assert_eq!(
        diagnostics.lines().next(),
        Some(
            format!(
                "daemon.afk:1:1: error: constant cycle: {}",
                path.join(" -> ")
            )
            .as_str()
        )
    );
    assert!(values.lines().any(|line| line == "C0 [C0] = -"), "{values}");
}

/// A chain of constants `C0` to `C{n}` that wrap one another in `form`, one per line
/// from line 1: each link is the next one wrapped (`[ C1 ]`, `{ k: C1 }`,
/// `Repo { next C1 }`, `{ a: [ C1 ] }[K]`), and the last is `leaf`. The struct and key
/// the forms need are declared after it.
fn wrapping(form: &str, n: usize, leaf: &str) -> String {
    let mut text: String = (0..n).fold(String::new(), |mut out, i| {
        let next = format!("C{}", i + 1);
        let wrapped = match form {
            "list" => format!("[ {next} ]"),
            "map" => format!("{{ k: {next} }}"),
            "struct" => format!("Repo {{ next {next} }}"),
            "nil" => format!("{{ a: [ {next} ] }}[K]"),
            _ => unreachable!("no form {form}"),
        };
        let _ = writeln!(out, "C{i} :: {wrapped}");
        out
    });
    let _ = writeln!(
        text,
        "C{n} :: {leaf}\n\nRepo :: struct {{ next: Repo? }}\nK :: \"b\""
    );
    text
}

/// "nesting deeper than 256" at the constant on `line`, `text`.
fn too_deep(line: usize, text: &str) -> String {
    let marks = "^".repeat(text.find(' ').expect("a space in the line"));
    format!(
        "daemon.afk:{line}:1: error: nesting deeper than 256\n{text}\n{marks}\n  \
         hint: lists, maps and structs nest at most 256 deep in a constant's value \
         and in its type\n"
    )
}

#[test]
fn a_chain_that_wraps_255_deep_loads_and_one_more_is_the_bound() {
    // A value nests as deep as source does (§4.1), its innermost value a level: `C0`
    // is 256 deep and loads, and one more level is one error at `C0`, which has no
    // value. `C1`, the chain below it, keeps its own.
    let forms = [
        ("list", "1", "[ ", "1", " ]"),
        ("map", "1", "{ k: ", "1", " }"),
        // `Repo{ next: nil }` is 2 deep itself, written as a settings body.
        ("struct", "Repo { next nil }", "Repo{ next: ", "nil", " }"),
    ];
    for (form, leaf, open, inner, close) in forms {
        let leaf_depth = if form == "struct" { 2 } else { 1 };
        let shown = |depth: usize| {
            let wraps = depth - 1;
            format!("{}{inner}{}", open.repeat(wraps), close.repeat(wraps))
        };
        let links = 256 - leaf_depth;
        let (diagnostics, values) =
            on_a_2_mib_thread(vec![("daemon.afk".into(), wrapping(form, links, leaf))]);
        assert_text(&diagnostics, "");
        let c0 = values.lines().find(|l| l.starts_with("C0 ")).unwrap();
        assert_eq!(c0, format!("C0 [C0] = {}", shown(256)), "{form}");

        let (diagnostics, values) =
            on_a_2_mib_thread(vec![("daemon.afk".into(), wrapping(form, links + 1, leaf))]);
        let first = match form {
            "list" => "C0 :: [ C1 ]",
            "map" => "C0 :: { k: C1 }",
            _ => "C0 :: Repo { next C1 }",
        };
        assert_text(&diagnostics, &too_deep(1, first));
        let line = |name: &str| {
            let lead = format!("{name} ");
            values
                .lines()
                .find(|l| l.starts_with(&lead))
                .unwrap()
                .to_owned()
        };
        assert_eq!(line("C0"), "C0 [C0] = -", "{form}");
        assert_eq!(line("C1"), format!("C1 [C1] = {}", shown(256)), "{form}");
    }
}

#[test]
fn the_checker_bounds_a_constant_type_whose_value_stays_shallow() {
    // `{ a: [ C1 ] }[K]` reads a computed key, so every link's value is `nil`, while its
    // type, `list[…]?`, nests one level deeper per link. The checker cuts the type by
    // the value's bound, so the chain is one error where its type crosses it, and every
    // cut above that one, over the `Unknown` it left, is silent.
    let (diagnostics, values) =
        on_a_2_mib_thread(vec![("daemon.afk".into(), wrapping("nil", 255, "1"))]);
    assert_text(&diagnostics, "");
    assert!(values.contains("C0 [C0] = nil\n"), "{values}");

    let first = "C0 :: { a: [ C1 ] }[K]";
    let (diagnostics, values) =
        on_a_2_mib_thread(vec![("daemon.afk".into(), wrapping("nil", 256, "1"))]);
    assert_text(&diagnostics, &too_deep(1, first));
    assert!(values.contains("C0 [C0] = nil\n"), "{values}");

    let (diagnostics, _) =
        on_a_2_mib_thread(vec![("daemon.afk".into(), wrapping("nil", 9_999, "1"))]);
    let crossing = 9_999 - 256;
    assert_text(
        &diagnostics,
        &too_deep(
            crossing + 1,
            &format!("C{crossing} :: {{ a: [ C{} ] }}[K]", crossing + 1),
        ),
    );
}

#[test]
fn a_wrapping_chain_of_10000_is_one_error_on_a_2_mib_thread() {
    // Unbounded, the chain would grow its value a level per link: 10,000 links would hold about 50
    // million copied nodes and overflow the stack. Bounded, it is one error where it crosses 256,
    // and every link above that one has no value, silently.
    for (form, leaf, wrapped) in [
        ("list", "1", "[ C{} ]"),
        ("map", "1", "{ k: C{} }"),
        ("struct", "Repo { next nil }", "Repo { next C{} }"),
    ] {
        let (diagnostics, values) =
            on_a_2_mib_thread(vec![("daemon.afk".into(), wrapping(form, 9_999, leaf))]);
        let leaf_depth = if form == "struct" { 2 } else { 1 };
        // The link 257 deep, counted down from the leaf on line 10,000.
        let crossing = 9_999 + leaf_depth - 257;
        let text = format!(
            "C{crossing} :: {}",
            wrapped.replace("{}", &(crossing + 1).to_string())
        );
        assert_text(&diagnostics, &too_deep(crossing + 1, &text));
        assert!(values.contains("C0 [C0] = -\n"), "{form}");
        let below = format!("C{} [C{0}] = ", crossing + 1);
        assert!(values.contains(&below), "{form}");
    }
}

/// `[ {item}, … ]` of `n` items, as a constant is written and its value prints.
fn list_of(item: &str, n: usize) -> String {
    format!("[ {} ]", vec![item; n].join(", "))
}

/// `A1` to `A4`, each ten of the one before: `A1` is 11 values, `A4` 11,111.
fn tens() -> String {
    let mut text = format!("A1 :: {}\n", list_of("1", 10));
    for i in 2..=4 {
        let _ = writeln!(text, "A{i} :: {}", list_of(&format!("A{}", i - 1), 10));
    }
    text
}

/// "value larger than …" at the constant on `line`, `text`, past `bound`.
fn too_large(line: usize, text: &str, bound: &str) -> String {
    let marks = "^".repeat(text.find(' ').expect("a space in the line"));
    format!(
        "daemon.afk:{line}:1: error: value larger than {bound}\n{text}\n{marks}\n  \
         hint: a constant's value holds at most 100000 values and 4 MiB of text, and each \
         constant it reads counts whole\n"
    )
}

/// The value line of `name` in `values`.
fn value_line<'v>(values: &'v str, name: &str) -> &'v str {
    let lead = format!("{name} ");
    values
        .lines()
        .find(|l| l.starts_with(&lead))
        .expect("a value line for the name")
}

#[test]
fn a_value_at_the_size_bound_loads_and_one_more_is_the_bound() {
    // A value holds at most 100,000 values (§4.1), each list one besides its items: `AT`
    // is exactly 100,000 and loads, and `OVER`, one more, is one error at `OVER`, which
    // has no value, so `READ` fails silently.
    let main = format!(
        "{}AT :: {}\nOVER :: [ {}, [] ]\nREAD :: [ OVER ]\n",
        tens(),
        list_of("A4", 9),
        ["A4"; 9].join(", "),
    );
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afk".into(), main)]);
    let over = format!("OVER :: [ {}, [] ]", ["A4"; 9].join(", "));
    assert_text(&diagnostics, &too_large(6, &over, "100000 values"));

    let a1 = list_of("1", 10);
    let a4 = list_of(&list_of(&list_of(&a1, 10), 10), 10);
    assert_eq!(
        value_line(&values, "AT"),
        format!("AT [AT] = {}", list_of(&a4, 9))
    );
    assert_eq!(value_line(&values, "OVER"), "OVER [OVER] = -");
    assert_eq!(value_line(&values, "READ"), "READ [READ] = -");
}

#[test]
fn a_constant_forced_inside_another_counts_only_its_own_reads() {
    // `INST` reads `BIG`, a struct constant, which is evaluated while `INST` is, and `BIG`
    // reads `A4`, forced while `BIG` is. Each counts only what it reads itself: `INST`
    // copies 88,890 values (`BIG` whole, 11,113, and seven `A4`), and would cross the
    // bound if it paid for `BIG`'s 11,111 too.
    let main = format!(
        "INST :: [ BIG.held.items, {} ]\n\nHolder :: struct {{ items: list[list[list[list[int]]]] }}\n\
         Batch :: struct {{ held: Holder }}\n\nBIG :: Batch {{\n  held Holder{{ items: A4 }}\n}}\n\n{}",
        ["A4"; 7].join(", "),
        tens(),
    );
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afk".into(), main)]);
    assert_text(&diagnostics, "");
    let a1 = list_of("1", 10);
    let a4 = list_of(&list_of(&list_of(&a1, 10), 10), 10);
    assert_eq!(
        value_line(&values, "INST"),
        format!("INST [INST] = {}", list_of(&a4, 8))
    );
}

#[test]
fn text_at_the_size_bound_loads_and_one_byte_more_is_the_bound() {
    // A value holds at most 4 MiB of text (§4.1): `S0` doubles a 16-byte string 18 times,
    // to exactly 4 MiB, and loads; `OVER` adds a 3-byte `✓` and is one error.
    let mut main: String = (0..18).fold(String::new(), |mut out, i| {
        let _ = writeln!(out, "S{i} :: \"#{{S{}}}#{{S{0}}}\"", i + 1);
        out
    });
    main += "S18 :: \"0123456789abcdef\"\nOVER :: \"#{S0}✓\"\n";
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afk".into(), main)]);
    assert_text(
        &diagnostics,
        &too_large(20, "OVER :: \"#{S0}✓\"", "4 MiB of text"),
    );
    let s0 = value_line(&values, "S0");
    let text = s0.strip_prefix("S0 [S0] = ").unwrap();
    assert_eq!(text.len(), (4 << 20) + 2, "4 MiB in quotes");
    assert_eq!(text, format!("\"{}\"", "0123456789abcdef".repeat(1 << 18)));
    assert_eq!(value_line(&values, "OVER"), "OVER [OVER] = -");
}

/// The first int of `A4`, each read of a list a `T?` that `??` gives a fallback.
const FIRST_OF_A4: &str = "(((A4[0] ?? [ ])[0] ?? [ ])[0] ?? [ ])[0] ?? 0";

#[test]
fn a_reader_past_the_bound_copies_nothing() {
    // A read pays for the whole value it reads before it is copied (§4.1), so `WIDE`,
    // which built would be 10,000 copies of `A4`, about 111 million values, is one error
    // with nothing built. A read counts whole however little of it is kept: `FIRST`
    // keeps one value of each `A4` it reads, and still counts ten of them.
    let main = format!(
        "{}WIDE :: {}\nFIRST :: {}\n",
        tens(),
        list_of("A4", 10_000),
        list_of(FIRST_OF_A4, 10),
    );
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afk".into(), main)]);
    let wide = format!("WIDE :: {}", list_of("A4", 10_000));
    let first = format!("FIRST :: {}", list_of(FIRST_OF_A4, 10));
    assert_text(
        &diagnostics,
        &(too_large(5, &wide, "100000 values") + &too_large(6, &first, "100000 values")),
    );
    assert_eq!(value_line(&values, "WIDE"), "WIDE [WIDE] = -");
    assert_eq!(value_line(&values, "FIRST"), "FIRST [FIRST] = -");
}

/// "constants read more than …" at `name` on `line`, `text`, past `bound`.
fn too_much_read(line: usize, text: &str, name: &str, bound: &str) -> String {
    let column = text.find(name).expect("the name in the line");
    let marks = " ".repeat(column) + &"^".repeat(name.len());
    format!(
        "daemon.afk:{line}:{}: error: constants read more than {bound} in all\n{text}\n\
         {marks}\n  hint: the constants of a load read at most 400000 values and 16 MiB of \
         text in all, and each read counts the constant it reads whole\n",
        column + 1
    )
}

/// The value of `name` in `values`, as it prints after its name and identity.
fn value_of<'v>(values: &'v str, name: &str) -> &'v str {
    let line = value_line(values, name);
    &line[line.find(" = ").expect("` = ` in the value line") + 3..]
}

/// `R1 :: AT` and `R2 :: AT`, each 100,000 values, after `tens()` and `AT`, nine `A4`:
/// what the load has read is then 312,329 values.
fn read_twice() -> String {
    format!("{}AT :: {}\nR1 :: AT\nR2 :: AT\n", tens(), list_of("A4", 9))
}

#[test]
fn a_load_at_the_read_bound_loads_and_one_value_more_is_the_bound() {
    // A load's constants read at most 400,000 values in all (§4.1): `tens()` reads
    // 12,330, `AT` 99,999, `R1` and `R2` 100,000 each, `R3` 77,777, `R4` 8,888, `R5` 999
    // and `R6` 7, exactly 400,000, and the load is clean. `OVER` reads one more and is one
    // error, with no value, and `LATE`, past the bound too, fails without a message.
    let main = format!(
        "{}R3 :: {}\nR4 :: {}\nR5 :: {}\nONE :: 1\nR6 :: {}\n",
        read_twice(),
        list_of("A4", 7),
        list_of("A3", 8),
        list_of("A2", 9),
        list_of("ONE", 7),
    );
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afk".into(), main.clone())]);
    assert_text(&diagnostics, "");
    assert_eq!(value_of(&values, "R1"), value_of(&values, "AT"));
    assert_eq!(value_of(&values, "R6"), list_of("1", 7));

    let main = main + "OVER :: ONE\nLATE :: ONE\n";
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afk".into(), main)]);
    assert_text(
        &diagnostics,
        &too_much_read(13, "OVER :: ONE", "OVER", "400000 values"),
    );
    assert_eq!(value_of(&values, "R6"), list_of("1", 7));
    assert_eq!(value_of(&values, "OVER"), "-");
    assert_eq!(value_of(&values, "LATE"), "-");
}

#[test]
fn a_load_at_the_text_read_bound_loads_and_one_byte_more_is_the_bound() {
    // A load's constants read at most 16 MiB of text in all (§4.1): the doubling of `S18`
    // into `S0` reads 8 MiB less 32 bytes, `R1` and `R2` 4 MiB each and `R3` 32 bytes,
    // exactly 16 MiB, and the load is clean. `OVER` reads 16 bytes more and is one error.
    let mut main: String = (0..18).fold(String::new(), |mut out, i| {
        let _ = writeln!(out, "S{i} :: \"#{{S{}}}#{{S{0}}}\"", i + 1);
        out
    });
    main += "S18 :: \"0123456789abcdef\"\nR1 :: S0\nR2 :: S0\nR3 :: S17\n";
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afk".into(), main.clone())]);
    assert_text(&diagnostics, "");
    let s17 = format!("\"{}\"", "0123456789abcdef".repeat(2));
    assert_eq!(value_of(&values, "R3"), s17);

    let main = main + "OVER :: S18\n";
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afk".into(), main)]);
    assert_text(
        &diagnostics,
        &too_much_read(23, "OVER :: S18", "OVER", "16 MiB of text"),
    );
    assert_eq!(value_of(&values, "OVER"), "-");
}

/// `C0 :: [ C1, C1 ]` to `C15 :: 1` on lines 1 to 16, `C0` 65,535 values, then `A0` to
/// `A{n - 1}`, each `form` with `C0` for `{}`.
fn readers(form: &str, n: usize) -> String {
    let mut text: String = (0..15).fold(String::new(), |mut out, i| {
        let _ = writeln!(out, "C{i} :: [ C{}, C{0} ]", i + 1);
        out
    });
    text += "C15 :: 1\n";
    for i in 0..n {
        let _ = writeln!(text, "A{i} :: {}", form.replace("{}", "C0"));
    }
    text
}

#[test]
fn aliases_of_a_large_value_are_one_error_where_the_reads_cross() {
    // Every read copies what it reads (§4.1), so 1,000 constants that each read `C0`,
    // 65,535 values, would hold 65 million. The chain reads 131,038 values and each
    // reader 65,535, so `A4`, on line 21, crosses the load's bound: one error, and every
    // reader after it fails without a message. The readers under it keep their values.
    for form in ["{}", "[ {} ]", "{}[0]"] {
        let main = readers(form, 1_000);
        let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afk".into(), main)]);
        let a4 = format!("A4 :: {}", form.replace("{}", "C0"));
        assert_text(&diagnostics, &too_much_read(21, &a4, "A4", "400000 values"));
        let expected = match form {
            "{}" => value_of(&values, "C0").to_owned(),
            "[ {} ]" => list_of(value_of(&values, "C0"), 1),
            _ => value_of(&values, "C1").to_owned(),
        };
        assert_eq!(value_of(&values, "A3"), expected, "{form}");
        assert_eq!(value_of(&values, "A4"), "-", "{form}");
        assert_eq!(value_of(&values, "A999"), "-", "{form}");
    }
}

#[test]
fn a_crossing_is_reported_by_the_constant_whose_own_read_crossed() {
    // `INST` reads `BIG`, a struct constant, which `deps(INST)` lists, so `BIG` is evaluated
    // in a frame of its own before `INST`'s. `BIG` is declared before its struct, so the
    // default of `extra` is forced while `BIG` is being evaluated, and counts its own
    // reads in a fresh charge. The load has read 390,106 values before `BIG`.
    let main = |held: &str, extra: &str| {
        format!(
            "{}R3 :: {}\nINST :: [ BIG.held.items ]\n\nBIG :: Batch {{\n  held Holder{{ items: {held} }}\n}}\n\n\
             Holder :: struct {{ items: list[list[list[list[int]]]] }}\n\
             Batch :: struct {{ held: Holder, extra: list[list[list[list[int]]]] = {extra} }}\n",
            read_twice(),
            list_of("A4", 7),
        )
    };
    // `BIG` reads nine `A3`, 9,999 values, and crosses; the default then reads past the
    // bound and fails without a message. One error, at `BIG`.
    let (diagnostics, values) = on_a_2_mib_thread(vec![(
        "daemon.afk".into(),
        main(&list_of("A3", 9), "[ A3 ]"),
    )]);
    assert_text(
        &diagnostics,
        &too_much_read(11, "BIG :: Batch {", "BIG", "400000 values"),
    );
    assert_eq!(value_of(&values, "BIG"), "-");
    assert_eq!(value_of(&values, "INST"), "-");

    // `BIG` reads one `A3`, and the default nine, which cross: one error, at the default,
    // and `BIG`, which reads it, fails without a message.
    let (diagnostics, values) = on_a_2_mib_thread(vec![(
        "daemon.afk".into(),
        main("[ A3 ]", &list_of("A3", 9)),
    )]);
    let batch = format!(
        "Batch :: struct {{ held: Holder, extra: list[list[list[list[int]]]] = {} }}",
        list_of("A3", 9)
    );
    assert_text(
        &diagnostics,
        &too_much_read(16, &batch, "extra", "400000 values"),
    );
    assert_eq!(value_of(&values, "BIG"), "-");
    assert_eq!(value_of(&values, "INST"), "-");
}

/// `{name} :: [ "{item}", … ]` on one line, a literal of `n` values with the list,
/// which reads nothing.
fn list_of_strings(name: &str, item: &str, n: usize) -> String {
    format!("{name} :: {}\n", list_of(&format!("\"{item}\""), n - 1))
}

/// `P`, 100,000 values.
fn hundred_thousand(name: &str, item: &str) -> String {
    list_of_strings(name, item, 100_000)
}

/// Proc `name`, which reads `value` `n` times, one read a line from the line after its
/// name, then tests the last read against `empty`.
fn reading(name: &str, value: &str, n: usize, empty: &str) -> String {
    let reads = format!("  mut x := {value}\n") + &format!("  x = {value}\n").repeat(n - 1);
    format!("{name} :: proc() {{\n{reads}  if x == {empty} {{\n    $ echo hi\n  }}\n}}\n")
}

/// The line of `text` that is `line`, counted from 1.
fn line_of(text: &str, line: &str) -> usize {
    let mut at = text.lines().enumerate().filter(|(_, l)| *l == line);
    let (i, _) = at.next().unwrap_or_else(|| panic!("no line {line:?}"));
    assert!(at.next().is_none(), "one line {line:?}");
    i + 1
}

#[test]
fn code_reads_at_the_read_bound_build_and_one_more_is_the_bound() {
    // Each read of a constant in code is copied into the program whole (§4.1), so it
    // counts against the load's read bound. `P` reads nothing; four reads of it are
    // exactly 400,000 values, which build, each read holding `P`'s value. A fifth is one
    // error, at that read.
    let main = hundred_thousand("P", "p") + &reading("go", "P", 4, "[ ]");
    let dir = config_dir(&[("daemon.afk", &main)]);
    let program = build_ir(dir.path(), &[], &[]).expect("a load at the bound builds");
    let p = Value::List(vec![Value::Str("p".into()); 99_999]);
    let [go] = program.procs.as_slice() else {
        panic!("one proc: {:?}", program.procs.len());
    };
    let reads: Vec<&Expr> = go
        .code
        .body
        .stmts
        .iter()
        .filter_map(|stmt| match &stmt.kind {
            StmtKind::Let { value, .. } | StmtKind::Assign { value, .. } => Some(value),
            _ => None,
        })
        .collect();
    assert_eq!(reads.len(), 4);
    for read in reads {
        assert!(
            matches!(read, Expr::Value(value) if *value == p),
            "every read holds P"
        );
    }

    // `P` is line 1 and `go` line 2, so the fifth read is line 7.
    let main = hundred_thousand("P", "p") + &reading("go", "P", 5, "[ ]");
    let dir = config_dir(&[("daemon.afk", &main)]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        &too_much_read(7, "  x = P", "P", "400000 values"),
    );
}

#[test]
fn every_code_and_setting_read_of_a_constant_counts() {
    // Each read the IR builder copies counts (§4.1): a name or a package's member, of a
    // constant, a local constant or a struct constant, in a proc, a slot, a parameter's
    // default or a setting. Each form comes after `before` has read `P`, 100,000 values,
    // four times, the bound; a local constant's value and a struct constant's field read `P`
    // or `H` once more at load, so `before` reads `P` three times there.
    let services = "import \"afkd\"\nimport \"svc:fswatch\"\nimport \"svc:interval\"\n";
    let box_of_h = format!(
        "Box :: struct {{\n  items: list[str],\n}}\n\n{}B :: Box {{\n  items H\n}}\n",
        list_of_strings("H", "h", 99_999),
    );
    let forms: [(&str, &str, usize, &str, &str, &str); 7] = [
        ("", "", 4, "after :: proc() -> list[str] {\n  return P\n}\n", "  return P", "P"),
        (
            "import \"other\"\n",
            "",
            4,
            "after :: proc() -> list[str] {\n  return other.Q\n}\n",
            "  return other.Q",
            "other.Q",
        ),
        (
            "",
            "",
            3,
            "after :: proc() -> list[str] {\n  L :: P\n  return L\n}\n",
            "  return L",
            "L",
        ),
        (
            "",
            &box_of_h,
            3,
            "after :: proc() -> list[str] {\n  return B.items\n}\n",
            "  return B.items",
            "B",
        ),
        (
            services,
            "",
            4,
            "w :: service(interval) {\n  every 1h\n  on_run proc(_run: afkd.Run) {\n    if P == [ ] {\n      $ echo hi\n    }\n  }\n}\n",
            "    if P == [ ] {",
            "P",
        ),
        (
            "",
            "",
            4,
            "after :: proc(x := P) -> list[str] {\n  return x\n}\n",
            "after :: proc(x := P) -> list[str] {",
            "P",
        ),
        (
            services,
            "",
            4,
            "w :: service(fswatch) {\n  paths \"src\"\n  ignore P\n  work_dir \"/srv/w\"\n  \
             on_run proc(_run: afkd.Run, _changes: list[str]) {\n    $ echo hi\n  }\n}\n",
            "  ignore P",
            "P",
        ),
    ];
    for (imports, decls, prior, form, line, name) in forms {
        let main = format!(
            "{imports}{}{decls}{}{form}",
            hundred_thousand("P", "p"),
            reading("before", "P", prior, "[ ]"),
        );
        let other = hundred_thousand("Q", "q");
        let dir = config_dir(&[("daemon.afk", &main), ("other/q.afk", &other)]);
        assert_typecheck(
            dir.path(),
            &[],
            &[],
            &too_much_read(line_of(&main, line), line, name, "400000 values"),
        );
    }
}

#[test]
fn a_struct_constant_field_and_a_constant_value_are_counted_once() {
    // What a constant's value or a struct constant's field reads, the evaluator counted
    // (§4.1): the checker does not count it again. `B`'s field reads `H`, 99,999
    // values, and `Q` reads `P`, 100,000; each with three reads of `P` in code is under
    // or at the bound, and builds, where counting the read twice would cross it.
    let box_of_h = format!(
        "Box :: struct {{\n  items: list[str],\n}}\n\n{}B :: Box {{\n  items H\n}}\n",
        list_of_strings("H", "h", 99_999),
    );
    for decls in [box_of_h.as_str(), "Q :: P\n"] {
        let main = format!(
            "{}{decls}{}",
            hundred_thousand("P", "p"),
            reading("go", "P", 3, "[ ]")
        );
        let dir = config_dir(&[("daemon.afk", &main)]);
        if let Err(errors) = build_ir(dir.path(), &[], &[]) {
            panic!("{decls:?} builds, got:\n{errors}");
        }
    }
}

#[test]
fn a_code_read_past_the_text_read_bound_is_the_bound() {
    // The text half of the read bound counts code's reads too (§4.1): the doubling into
    // `S0`, 4 MiB, reads 8 MiB less 32 bytes, and two reads of `S0` in code take the
    // load to 16 MiB less 32 bytes, which builds. A third is one error, at that read.
    let mut chain: String = (0..18).fold(String::new(), |mut out, i| {
        let _ = writeln!(out, "S{i} :: \"#{{S{}}}#{{S{0}}}\"", i + 1);
        out
    });
    chain += "S18 :: \"0123456789abcdef\"\n";
    let main = chain.clone() + &reading("go", "S0", 2, "\"\"");
    let dir = config_dir(&[("daemon.afk", &main)]);
    if let Err(errors) = build_ir(dir.path(), &[], &[]) {
        panic!("two reads build, got:\n{errors}");
    }

    // The chain is lines 1 to 19 and `go` line 20, so the third read is line 23.
    let main = chain + &reading("go", "S0", 3, "\"\"");
    let dir = config_dir(&[("daemon.afk", &main)]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        &too_much_read(23, "  x = S0", "S0", "16 MiB of text"),
    );
}

#[test]
fn a_nested_map_constant_is_exact_read_whole_and_by_key() {
    // A map's entries are a sorted list (§4.1): in byte-wise key order whatever order
    // they are written in, the first of a key written twice kept, each read by key, and a
    // map nested 100 deep whole at every level, read whole and read down to its leaf.
    let deep = format!("{}1{}", "{ a: ".repeat(100), " }".repeat(100));
    let main = format!(
        r#"W :: struct {{ a: W?, n: int }}
M     :: {{
  "日本 ✓": {{ b: 2, a: 1, "": 0 }},
  z:       {{ b: 3, b: 4 }},
  a:       {{ }},
}}
WHOLE :: M
ROW   :: M["日本 ✓"]
CELL  :: M["日本 ✓"]["b"]
FIRST :: M["z"]["b"]
DEEP  :: {deep}
COPY  :: DEEP
LEAF  :: DEEP{}
S :: W {{
  n 1
  a W{{ a: nil, n: 2 }}
}}
SA    :: S.a
"#,
        r#"["a"]"#.repeat(100)
    );
    let dir = config_dir(&[("daemon.afk", &main)]);
    assert_check(dir.path(), &[], &[], "");
    let program = load_dir(dir.path(), &[]);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    let values = values(&resolved, "main");
    let m = r#"{ a: { }, z: { b: 3 }, "日本 ✓": { "": 0, a: 1, b: 2 } }"#;
    assert_eq!(value_of(&values, "M"), m);
    assert_eq!(value_of(&values, "WHOLE"), m);
    assert_eq!(value_of(&values, "ROW"), r#"{ "": 0, a: 1, b: 2 }"#);
    assert_eq!(value_of(&values, "CELL"), "2");
    assert_eq!(value_of(&values, "FIRST"), "3");
    assert_eq!(value_of(&values, "LEAF"), "1");
    assert_eq!(value_of(&values, "DEEP"), deep);
    assert_eq!(value_of(&values, "COPY"), deep);
    assert_eq!(value_of(&values, "S"), "W{ a: W{ a: nil, n: 2 }, n: 1 }");
    assert_eq!(value_of(&values, "SA"), "W{ a: nil, n: 2 }");

    // The same, through the value itself.
    let names = &resolved.packages["main"].names;
    let value = |name: &str| names[name].value.as_ref().expect(name);
    let map = |entries: &[(&str, Value)]| {
        Value::Map(
            entries
                .iter()
                .map(|(key, value)| (key.to_string(), value.clone()))
                .collect(),
        )
    };
    let Value::Map(m) = value("M") else {
        panic!("M is a map: {:?}", value("M"));
    };
    assert_eq!(
        Value::Map(m.clone()),
        map(&[
            ("a", map(&[])),
            ("z", map(&[("b", Value::Int(3))])),
            (
                "日本 ✓",
                map(&[
                    ("", Value::Int(0)),
                    ("a", Value::Int(1)),
                    ("b", Value::Int(2)),
                ]),
            ),
        ])
    );
    assert_eq!(m.keys().collect::<Vec<_>>(), ["a", "z", "日本 ✓"]);
    let Some(Value::Map(row)) = m.get("日本 ✓") else {
        panic!("a row is a map: {m:?}");
    };
    assert_eq!(row.get("b"), Some(&Value::Int(2)));
    assert_eq!(m.get("missing"), None);
    assert_eq!(value("WHOLE"), value("M"));
    assert_eq!(value("COPY"), value("DEEP"));
    let mut level = value("DEEP");
    for _ in 0..100 {
        let Value::Map(entries) = level else {
            panic!("every level is a map: {level:?}");
        };
        assert_eq!(entries.len(), 1);
        level = entries.get("a").expect("each level holds `a`");
    }
    assert_eq!(level, &Value::Int(1));
}

/// The type each top-level constant of a tree held in memory has, `Checked::const_types`,
/// which `afkd doc` shows beside the value the resolver read: a constant's by its value, a
/// struct constant written as a settings body by its struct.
#[test]
fn checked_types_every_top_level_constant() {
    use std::collections::BTreeMap;
    use std::path::Path;

    use afkd_lang::{
        check_with_const_types, load_from, CheckOptions, Evaluation, LoadOptions, Tests, Tree,
    };

    use crate::support::{agents, test_hostname, TestSchemas};

    let files = BTreeMap::from([(
        "daemon.afk".to_owned(),
        r#"Stage :: enum { Review, Done }

Target :: struct {
  name: str,
  tier: int = 2,
}

REPO   :: "git@example.com:基盤/repo.git"
STAGES :: [Stage.Review]
PROD   :: Target {
  name "prod"
}
LITERAL :: Target{ name: "stage" }
"#
        .to_owned(),
    )]);
    let load = LoadOptions {
        installed: &[],
        by_hand: false,
        agents: agents(),
        tests: Tests::Skip,
    };
    let program = load_from(Tree::Memory(&files), Path::new("daemon.afk"), &load);
    let env = env_of(&[]);
    let schemas = TestSchemas::new();
    let hostname = test_hostname;
    let resolve_opts = afkd_lang::ResolveOptions {
        installed: &[],
        schemas: &schemas,
        env: &env,
        hostname: &hostname,
        zone: None,
        evaluation: Evaluation::Load,
        tests: Tests::Skip,
    };
    let resolved = resolve(&program, &resolve_opts);
    let check_opts = CheckOptions {
        installed: &[],
        schemas: &schemas,
        env: &env,
        evaluation: Evaluation::Load,
    };
    let checked = check_with_const_types(&program, &resolved, &check_opts);
    assert!(program.diagnostics.is_empty() && checked.diagnostics.is_empty());
    let shown: Vec<(&str, String)> = checked
        .const_types
        .iter()
        .map(|((pkg, name), ty)| {
            assert_eq!(pkg, "main");
            (name.as_str(), ty.to_string())
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("LITERAL", "Target".to_owned()),
            ("PROD", "Target".to_owned()),
            ("REPO", "str".to_owned()),
            ("STAGES", "list[Stage]".to_owned()),
        ]
    );
}
