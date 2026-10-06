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
IN     :: [ 2 in [ 1, 2 ], "blog" in SITES, "x" in SITES ]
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
UNSET  :: env.HOOK_UNSET ?? "dev-hook"
EMPTY  :: (env.HOOK_EMPTY) ?? "dev-hook"
SET    :: env.HOOK_SET ?? "dev-hook"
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
IN [IN] = [ true, true, false ]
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
ORDER   :: [ PARK_AT >= 0.92, 0.5 in [ 0.25, 0.5 ], -0.0 == 0.0 ]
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
ORDER [ORDER] = [ true, true, true ]
OVER [OVER] = -
PARK_AT [PARK_AT] = 0.92
SUM [SUM] = 0.30000000000000004
TEXT [TEXT] = "2.0 0.92 1250.5 0.30000000000000004"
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
fn env_unset_without_a_default() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core:env"; import "vendor:claude"

TOKEN  :: env.GH_TOKEN
EMPTY  :: env.EMPTY_VAR
INSIDE :: "#{env.GH_TOKEN}" ?? "x"
FINE   :: env.GH_TOKEN ?? env.EMPTY_VAR ?? "x"
builder :: agent(claude) {
  model env.MODEL
  on_stop() {
    token := env.GH_TOKEN
    with env.vars({ A: "b" }) {
      $ echo #{env.HOME}
    }
    later := env["GH_#{token}"]
  }
}
"##,
    )]);
    assert_check(
        dir.path(),
        &[],
        &[("EMPTY_VAR", ""), ("HOME", "/home/user")],
        r##"daemon.afkd:3:11: error: environment variable GH_TOKEN is not set
TOKEN  :: env.GH_TOKEN
          ^^^^^^^^^^^^
  hint: set it in the daemon's environment, or give a default: env.GH_TOKEN ?? "…"
daemon.afkd:5:14: error: environment variable GH_TOKEN is not set
INSIDE :: "#{env.GH_TOKEN}" ?? "x"
             ^^^^^^^^^^^^
  hint: set it in the daemon's environment, or give a default: env.GH_TOKEN ?? "…"
daemon.afkd:8:9: error: environment variable MODEL is not set
  model env.MODEL
        ^^^^^^^^^
  hint: set it in the daemon's environment, or give a default: env.MODEL ?? "…"
daemon.afkd:10:14: error: environment variable GH_TOKEN is not set
    token := env.GH_TOKEN
             ^^^^^^^^^^^^
  hint: set it in the daemon's environment, or give a default: env.GH_TOKEN ?? "…"
"##,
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
for r in [ URLS.a ] {
  URLS[r] :: "https://#{r}"
}
for r in [ "a" ] {
  LOOP[r] :: LOOP.a
}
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
daemon.afkd:8:1: error: constant cycle: for r (daemon.afkd:8) -> for r (daemon.afkd:8)
for r in [ URLS.a ] {
^^^^^^^^^^^^^^^^^^^
  hint: a constant cannot depend on itself
daemon.afkd:12:3: error: constant cycle: LOOP.a -> LOOP.a
  LOOP[r] :: LOOP.a
  ^^^^^^^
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
        r##"import "core:fs"; import "vendor:claude"
import "@test/kanban"

builder :: agent(claude) { }
gate :: proc() { }
for r in [ "blog" ] {
  hooks[r] :: queue
}
CALL  :: len([ 1 ])
SEND  :: builder <- "x"
SELF  :: self
DEF   :: builder
PROC  :: gate
FN    :: sh
FS    :: fs.read_file
VALUE :: kanban.me
GROUP :: hooks
HOOK  :: hooks.blog
LIST  :: [ "a", builder ]
"##,
    )]);
    let installed = [support::provider(dir.path(), "@test/kanban")];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"daemon.afkd:9:10: error: a constant must be known at load: a call is not
CALL  :: len([ 1 ])
         ^^^^^^^^^^
  hint: a constant holds literals, other constants, env.*, operators, interpolation, lists, maps and struct literals
daemon.afkd:10:10: error: a constant must be known at load: an agent send is not
SEND  :: builder <- "x"
         ^^^^^^^^^^^^^^
  hint: a constant holds literals, other constants, env.*, operators, interpolation, lists, maps and struct literals
daemon.afkd:11:10: error: self is valid only in a service's own slots
SELF  :: self
         ^^^^
  hint: name the service instead
daemon.afkd:12:10: error: a constant must be known at load: agent "builder" is not
DEF   :: builder
         ^^^^^^^
  hint: a constant holds literals, other constants, env.*, operators, interpolation, lists, maps and struct literals
daemon.afkd:13:10: error: a constant must be known at load: proc "gate" is not
PROC  :: gate
         ^^^^
  hint: a constant holds literals, other constants, env.*, operators, interpolation, lists, maps and struct literals
daemon.afkd:14:10: error: a constant must be known at load: prelude function "sh" is not
FN    :: sh
         ^^
  hint: a constant holds literals, other constants, env.*, operators, interpolation, lists, maps and struct literals
daemon.afkd:15:10: error: a constant must be known at load: fs.read_file is not
FS    :: fs.read_file
         ^^^^^^^^^^^^
  hint: a constant holds literals, other constants, env.*, operators, interpolation, lists, maps and struct literals
daemon.afkd:16:10: error: a constant must be known at load: plugin value kanban.me is not
VALUE :: kanban.me
         ^^^^^^^^^
  hint: a constant holds literals, other constants, env.*, operators, interpolation, lists, maps and struct literals
daemon.afkd:17:10: error: a constant must be known at load: template hooks is not
GROUP :: hooks
         ^^^^^
  hint: a constant holds literals, other constants, env.*, operators, interpolation, lists, maps and struct literals
daemon.afkd:18:10: error: a constant must be known at load: queue "hooks.blog" is not
HOOK  :: hooks.blog
         ^^^^^^^^^^
  hint: a constant holds literals, other constants, env.*, operators, interpolation, lists, maps and struct literals
daemon.afkd:19:17: error: a constant must be known at load: agent "builder" is not
LIST  :: [ "a", builder ]
                ^^^^^^^
  hint: a constant holds literals, other constants, env.*, operators, interpolation, lists, maps and struct literals
"#,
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
fn env_empty_is_the_empty_string() {
    // Only an unset variable is absent: an empty one is a value, so `??` keeps it.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core:env"

EMPTY   :: env.EMPTY_VAR
FALLS   :: env.EMPTY_VAR ?? "x"
UNSET   :: env.UNSET_VAR ?? "x"
CHAINED :: env.UNSET_VAR ?? env.EMPTY_VAR ?? "x"
WRAPPED :: "[#{env.EMPTY_VAR}] 挨拶 ✓"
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
KEY   :: SITES.shop ?? "x"
"##,
    )]);
    assert_check(dir.path(), &[], &[], "");
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:4:10: error: the left side of ?? is never nil
KEY   :: SITES.shop ?? "x"
         ^^^^^^^^^^
  hint: ?? gives a fallback for a T? value (env[name], a map read m[k], a T? local or call), or an unset env.NAME
"#,
    );

    // A computed key reads `nil` when it is missing, in a template's body too.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"

SITES :: { blog: "/srv/日本 blog" }

for name in [ "blog", "shop" ] {
  DIRS[name] :: SITES[name] ?? "/srv/none"
}
"##,
    )]);
    assert_check(dir.path(), &[], &[], "");
    assert_text(
        &evaluated(dir.path(), &[], &[], "main"),
        r#"DIRS[blog] [DIRS.blog] (name = "blog") = "/srv/日本 blog"
DIRS[shop] [DIRS.shop] (name = "shop") = "/srv/none"
SITES [SITES] = { blog: "/srv/日本 blog" }
"#,
    );
}
