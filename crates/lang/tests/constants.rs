//! The constant evaluator over real config trees (lang-v2 §4.1, §5.7, §6, §14.6,
//! §19.2): values as `Display` prints them, deferred `run.*`, and every §18.2
//! "Constants" check as the full §18.1 text.

mod support;

use afkd_lang::{resolve, InstalledPlugin, PluginShape};
use support::{
    assert_check, assert_text, assert_typecheck, config_dir, env_of, load_dir, values, with_env,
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
            "daemon.afkd",
            r##"import "core:env"
import "shared"
import "@test/notes"

N      :: 1_000 * -2 + 10 / 3 - 1
LONG   :: 90m
BACK   :: -5m
TEXTS  :: "#{LONG} #{1500ms} #{N} #{true} #{0s}"
CHECKS :: !(1 < 2) || 3 >= 3 && "a" < "b"
EQ     :: [ LIST == [ 1, 2, 3 ], SITES != { }, 30s == 30000ms ]
PROMPT :: `
  日本語 🦀 #{N}
  ##{literal}
  `
LIST   :: [ 1 ] + [ 2, 3 ]
SITES  :: {
  blog:     { dir: "/srv/blog", port: 8080 },
  "web-ui": { dir: "/srv/ui", port: 8081 },
}
BLOG   :: SITES.blog.dir
UI     :: SITES["web-ui"].port
LAST   :: LIST[2]
SHARED :: shared.GREETING
NOTES  :: notes.TRIAGE
UNSET  :: env.get("HOOK_UNSET") ?? "dev-hook"
EMPTY  :: (env.get("HOOK_EMPTY")) ?? "dev-hook"
SET    :: env.get("HOOK_SET") ?? "dev-hook"
KEY    :: SITES.shop ?? { dir: "/srv/shop", port: 1 }
"##,
        ),
        (
            "shared/consts.afkd",
            "\nGREETING :: \"#{WHO}, \\\"hi\\\"\\n\"\nWHO :: \"world\"\n",
        ),
        ("plugins/@test/notes/notes.afkd", "\nTRIAGE :: 42\n"),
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
KEY [KEY] = { dir: "/srv/shop", port: 1 }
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
fn float_constants_evaluate_and_fault() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"

PARK_AT :: 0.92
BUDGET  :: 1_250.50
SUM     :: 0.1 + 0.2
NEG     :: -0.5 * 3.0
HALVES  :: [ 7.0 / 2.0, 1.0 / 3.0 ]
ORDER   :: [ PARK_AT >= 0.92, -0.0 == 0.0 ]
TEXT    :: "#{2.0} #{PARK_AT} #{BUDGET} #{SUM}"
E50     :: 100_000_000_000_000_000_000_000_000_000_000_000_000_000_000_000_000.0
FDIV    :: 1.0 / 0.0
NAN     :: 0.0 / 0.0
OVER    :: E50 * E50 * E50 * E50 * E50 * E50 * E50
"##,
    )]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:11:12: error: division by zero
FDIV    :: 1.0 / 0.0
           ^^^^^^^^^
daemon.afkd:12:12: error: division by zero
NAN     :: 0.0 / 0.0
           ^^^^^^^^^
daemon.afkd:13:12: error: float overflow
OVER    :: E50 * E50 * E50 * E50 * E50 * E50 * E50
           ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
"#,
    );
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
fn strings_join_in_a_constant() {
    // `+` on two strings folds at load like any other constant operator (§6.2).
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core:env"

BASE  :: "/srv/日本"
URL   :: BASE + "/api"
CHAIN :: "a" + BASE + "" + "🦀\n"
EMPTY :: "" + ""
CMP   :: "a" + "b" == "ab"
HOST  :: (env.get("HOOK_SET") ?? "x") + ":8080"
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
fn a_constant_holds_no_run_data() {
    // Run data is a slot's parameter; a constant is read at load, before any run.
    let dir = config_dir(&[(
        "daemon.afkd",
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
    let hint = "  hint: settings and constants are read at load, before any run; commands see the run's scratch dir as $AFKD_SCRATCH_DIR\n";
    assert_check(
        dir.path(),
        &[],
        &[],
        &[
            "daemon.afkd:4:12: error: unknown name \"run\"\nID      :: run.id\n           ^^^\n",
            "daemon.afkd:5:15: error: unknown name \"run\"\nSCRATCH :: \"#{run.scratch_dir}/x\"\n              ^^^\n",
            "daemon.afkd:6:20: error: unknown name \"run\"\nPATHS   :: [ REPO, run.scratch_dir ]\n                   ^^^\n",
            "daemon.afkd:8:13: error: unknown name \"run\"\nTURNS   :: (run.turns + 1) * 2\n            ^^^\n",
            "daemon.afkd:9:12: error: unknown name \"run\"\nCLAIM   :: run.claim ?? \"none\"\n           ^^^\n",
        ]
        .map(|diag| format!("{diag}{hint}"))
        .concat(),
    );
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
        "daemon.afkd",
        r##"import "core:env"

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
fn cycles_name_the_chain() {
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r##"
import "apps"

SELF  :: SELF
A     :: B + 1
B     :: A + 1
LATER :: A
"##,
        ),
        ("apps/a.afkd", "\nimport \"shared\"\nA :: shared.B\n"),
        ("shared/b.afkd", "\nimport \"apps\"\nB :: apps.A\n"),
    ]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r#"shared/b.afkd:2:8: error: import cycle: apps -> shared -> apps
import "apps"
       ^^^^^^
  hint: move what the packages share into one that each of them imports
daemon.afkd:4:1: error: constant cycle: SELF -> SELF
SELF  :: SELF
^^^^
  hint: a constant cannot depend on itself
daemon.afkd:5:1: error: constant cycle: A -> B -> A
A     :: B + 1
^
  hint: a constant cannot depend on itself
apps/a.afkd:3:1: error: constant cycle: apps.A -> shared.B -> apps.A
A :: shared.B
^
  hint: a constant cannot depend on itself
"#,
    );
}

#[test]
fn non_load_time_expressions() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core:env"; import "core:fs"; import "vendor:claude"
import "@test/kanban"

builder :: agent(claude) { }
gate :: proc() { }
CALL  :: len([ 1 ])
SEND  :: builder <- "x"
SELF  :: self
DEF   :: builder
PROC  :: gate
FN    :: sh
FS    :: fs.read_file
VALUE :: kanban.me
LIST  :: [ "a", builder ]
GET   :: env.get
"##,
    )]);
    let installed = [support::provider(dir.path(), "@test/kanban")];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"daemon.afkd:6:10: error: a constant must be known at load: a call is not
CALL  :: len([ 1 ])
         ^^^^^^^^^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
daemon.afkd:7:10: error: a constant must be known at load: an agent send is not
SEND  :: builder <- "x"
         ^^^^^^^^^^^^^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
daemon.afkd:8:10: error: self is valid only in a service's own slots
SELF  :: self
         ^^^^
  hint: name the service instead
daemon.afkd:9:10: error: a constant must be known at load: agent "builder" is not
DEF   :: builder
         ^^^^^^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
daemon.afkd:11:10: error: a constant must be known at load: prelude function "sh" is not
FN    :: sh
         ^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
daemon.afkd:12:10: error: a constant must be known at load: fs.read_file is not
FS    :: fs.read_file
         ^^^^^^^^^^^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
daemon.afkd:13:10: error: plugin kanban has no value "me": plugins expose no values
VALUE :: kanban.me
         ^^^^^^^^^
  hint: pass it in yourself: a constant of your own, or env.get("KANBAN_ME")
daemon.afkd:14:17: error: a constant must be known at load: agent "builder" is not
LIST  :: [ "a", builder ]
                ^^^^^^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
daemon.afkd:15:10: error: a constant must be known at load: env.get is not
GET   :: env.get
         ^^^^^^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
"#,
    );
}

#[test]
fn a_fail_in_a_constant_is_not_load_time() {
    // A constant is computed at load, before any run exists to fail (lang-v2 §7.10), and
    // both sides of `??` are evaluated, so a `fail(…)` fallback is the call error even
    // when the variable is set. The code reading them adds nothing.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core:env"

CHANNEL :: env.get("RELEASE_CHANNEL") ?? fail("RELEASE_CHANNEL is unset — 日本 ✓")
NOTHING :: fail()

go :: proc() {
  channel := CHANNEL
  nothing := NOTHING
  $ echo #{channel} #{nothing}
}
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[("RELEASE_CHANNEL", "stable")],
        r##"daemon.afkd:3:42: error: a constant must be known at load: a call is not
CHANNEL :: env.get("RELEASE_CHANNEL") ?? fail("RELEASE_CHANNEL is unset — 日本 ✓")
                                         ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
daemon.afkd:4:12: error: a constant must be known at load: a call is not
NOTHING :: fail()
           ^^^^^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
"##,
    );
}

#[test]
fn value_errors() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"

SITES :: { blog: "/srv/blog" }
DIV   :: 1 / 0
ADD   :: 9223372036854775807 + 1
SUB   :: -9223372036854775807 - 2
LIT   :: 3000000000000h
SUM   :: 2000000000000h + 2000000000000h
KEY   :: SITES.blgo
QUOTE :: SITES["nope"]
AT    :: [ 1, 2, 3 ][5]
NEG   :: [ 1 ][-1]
AFTER :: DIV + 1
TYPE  :: "a" + 1
"##,
    )]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:4:10: error: division by zero
DIV   :: 1 / 0
         ^^^^^
daemon.afkd:5:10: error: integer overflow
ADD   :: 9223372036854775807 + 1
         ^^^^^^^^^^^^^^^^^^^^^^^
daemon.afkd:6:10: error: integer overflow
SUB   :: -9223372036854775807 - 2
         ^^^^^^^^^^^^^^^^^^^^^^^^
daemon.afkd:7:10: error: duration overflow
LIT   :: 3000000000000h
         ^^^^^^^^^^^^^^
daemon.afkd:8:10: error: duration overflow
SUM   :: 2000000000000h + 2000000000000h
         ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
daemon.afkd:9:16: error: constant map SITES has no key "blgo"
KEY   :: SITES.blgo
               ^^^^
  hint: did you mean "blog"?
daemon.afkd:10:16: error: constant map SITES has no key "nope"
QUOTE :: SITES["nope"]
               ^^^^^^
  hint: its keys are blog
daemon.afkd:11:10: error: index 5 is out of range for a list of 3 items
AT    :: [ 1, 2, 3 ][5]
         ^^^^^^^^^^^^^^
  hint: its indexes are 0 to 2
daemon.afkd:12:10: error: index -1 is out of range for a list of 1 item
NEG   :: [ 1 ][-1]
         ^^^^^^^^^
  hint: its indexes are 0 to 0
"#,
    );
    // A failed constant has no value, nor does anything that reads it.
    let out = evaluated(dir.path(), &[], &[], "main");
    assert!(out.contains("AFTER [AFTER] = -\n"), "{out}");
    assert!(out.contains("TYPE [TYPE] = -\n"), "{out}");
}

#[test]
fn a_missing_key_through_parentheses_is_a_load_error_in_a_constant() {
    // The value decides, not the spelling: parentheses around the root, a part of the
    // path or the key leave a constant read, its missing key reported as `SITES.blgo`
    // and `SITES["nope"]` are, the parentheses around the shown base dropped.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"

SITES :: { blog: { dir: "/srv/日本 blog" }, "web-ui": { dir: "/srv/ui" } }
A :: (SITES).blgo
B :: (SITES.blog).nope
C :: ((SITES))["no-pe"]
D :: SITES[("no-pe")]
E :: (SITES)[("web-uj")]
"##,
    )]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:4:14: error: constant map SITES has no key "blgo"
A :: (SITES).blgo
             ^^^^
  hint: did you mean "blog"?
daemon.afkd:5:19: error: constant map SITES.blog has no key "nope"
B :: (SITES.blog).nope
                  ^^^^
  hint: its keys are dir
daemon.afkd:6:16: error: constant map SITES has no key "no-pe"
C :: ((SITES))["no-pe"]
               ^^^^^^^
  hint: its keys are blog, web-ui
daemon.afkd:7:13: error: constant map SITES has no key "no-pe"
D :: SITES[("no-pe")]
            ^^^^^^^
  hint: its keys are blog, web-ui
daemon.afkd:8:15: error: constant map SITES has no key "web-uj"
E :: (SITES)[("web-uj")]
              ^^^^^^^^
  hint: did you mean "web-ui"?
"#,
    );
}

#[test]
fn a_parenthesized_constant_read_is_plain_in_a_constant() {
    // `DIR` and `WEB` are plain strings, as `SITES.blog.dir` is, so they pass where a
    // `string` is expected.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"
SITES :: { blog: { dir: "/srv/日本 blog" }, "web-ui": { dir: "/srv/ui" } }
DIR :: (SITES)["blog"]["dir"]
WEB :: ((SITES))["web-ui"]["dir"]

need :: proc(s: string) {
  $ echo #{s}
}

go :: proc() {
  need(DIR)
  need(WEB)
}
"##,
    )]);
    assert_typecheck(dir.path(), &[], &[], "");
    assert_text(
        &evaluated(dir.path(), &[], &[], "main"),
        r#"DIR [DIR] = "/srv/日本 blog"
SITES [SITES] = { blog: { dir: "/srv/日本 blog" }, "web-ui": { dir: "/srv/ui" } }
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
        "daemon.afkd",
        r##"import "core:env"

EMPTY   :: env.get("EMPTY_VAR")
FALLS   :: env.get("EMPTY_VAR") ?? "x"
UNSET   :: env.get("UNSET_VAR") ?? "x"
CHAINED :: env.get("UNSET_VAR") ?? env.get("EMPTY_VAR") ?? "x"
WRAPPED :: "[#{env.get("EMPTY_VAR") ?? "-"}] 挨拶 ✓"
"##,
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
fn a_literal_key_is_never_nil_and_a_computed_one_may_be() {
    // `SITES.shop` is checked at load, so `??` on it is the checker's one error, and the
    // evaluator, which reads it as `nil` there, adds no missing key.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"

SITES :: { blog: "/srv/日本 blog" }
KEY   :: SITES["shop"] ?? "x"
"##,
    )]);
    assert_check(dir.path(), &[], &[], "");
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:4:10: error: the left side of ?? is never nil
KEY   :: SITES["shop"] ?? "x"
         ^^^^^^^^^^^^^
  hint: ?? gives a fallback for a T? value (env.get(name), a map read m[k], a T? local or call)
"#,
    );

    // A computed key reads `nil` when it is missing.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"

SITES :: { blog: "/srv/日本 blog" }
BLOG  :: "blog"
SHOP  :: "shop"
HERE  :: SITES[BLOG] ?? "/srv/none"
NONE  :: SITES[SHOP] ?? "/srv/none"
"##,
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
    // A compound is its parts added up, so it compares, sums and interpolates as the
    // one-unit literal of the same length does; `#{}` still writes two units, rounded.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"

EQ   :: [ 1h30m == 90m, 7d == 168h, 1s500ms == 1500ms, 2d12h == 60h, 1h90m == 150m ]
LESS :: 1h30m < 2h
SUM  :: 1h30m + 30m
TEXT :: "#{2d12h} #{1h90m} #{1s500ms}"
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
