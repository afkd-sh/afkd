//! The constant evaluator over real config trees (lang-v2 §4.1, §5.7, §6, §14.6,
//! §19.2): values as `Display` prints them, and the constants left without one. The
//! §18.2 "Constants" checks are the conformance cases in `tests/conformance/constants/`.

mod support;

use afkd_lang::{resolve, InstalledPlugin, PluginShape};
use support::{
    assert_check, assert_text, assert_typecheck, config_dir, env_of, load_dir, typecheck, values,
    with_env,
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
fn float_constants_evaluate() {
    // A fault leaves its constant without a value; its error is
    // `constants/float_constants_evaluate_and_fault`'s.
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
fn a_constant_that_reads_run_data_has_no_value() {
    // Run data is a slot's parameter; a constant is read at load, before any run. Its
    // errors are `constants/a_constant_holds_no_run_data`'s.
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
fn a_failed_constant_has_no_value() {
    // The errors are `constants/value_errors`'s.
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
    // A failed constant has no value, nor does anything that reads it.
    let out = evaluated(dir.path(), &[], &[], "main");
    assert!(out.contains("AFTER [AFTER] = -\n"), "{out}");
    assert!(out.contains("TYPE [TYPE] = -\n"), "{out}");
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
fn a_computed_key_may_be_nil_in_a_constant() {
    // A computed key reads `nil` when it is missing. A literal one is checked at load:
    // `constants/a_literal_key_is_never_nil_and_a_computed_one_may_be`.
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
    let links: String = (0..n)
        .map(|i| format!("{lead}{name}{i} :: {name}{} + 1\n", i + 1))
        .collect();
    links + &format!("{lead}{name}{n} :: 0\n")
}

#[test]
fn a_constant_chain_of_10000_links_evaluates_and_types_on_a_2_mib_thread() {
    // Neither the evaluator nor the checker spends a native frame per link: at a frame
    // per link, 10,000 links took about 200 MiB of stack. The chain is read through
    // each path a constant forces another by: a top-level name, a package's member, a
    // local constant, and a schema field's default.
    let n = 10_000;
    // Locals resolve by a scan of their block, so 1,000 of them, which natively took
    // about 8 MiB of stack, keep the test quick and still prove it.
    let locals = 1_000;
    let main = format!(
        "import \"other\"\n\n{}X :: other.D0\nY :: [ X, C0 ]\n\nSized :: schema {{\n  \
         size: int = C0,\n}}\n\nstandard :: Sized {{ }}\nZ :: standard.size\n\n\
         p :: proc() -> int {{\n{}  PROBE :: [ 0 ][ L0 ]\n  return PROBE\n}}\n",
        chain("C", n, ""),
        chain("L", locals, "  ")
    );
    let other = format!("\n{}", chain("D", n, ""));
    let (diagnostics, values) = on_a_2_mib_thread(vec![
        ("daemon.afkd".into(), main),
        ("other/chain.afkd".into(), other),
    ]);
    // The local chain's value shows in the one error, a probe's.
    let probe = n + 16 + locals;
    assert_text(
        &diagnostics,
        &format!(
            "daemon.afkd:{probe}:12: error: index 1000 is out of range for a list of 1 item\n  \
             PROBE :: [ 0 ][ L0 ]\n           ^^^^^^^^^^^\n  hint: its indexes are 0 to 0\n"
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
            "Sized [Sized] = -",
            "X [X] = 10000",
            "Y [Y] = [ 10000, 10000 ]",
            "Z [Z] = 10000",
            "p [p] = -",
            "standard [standard] = standard",
        ]
    );
}

#[test]
fn a_constant_cycle_of_1000_is_one_error_naming_every_link() {
    // The work stack holds the chain being forced, so the link that closes the cycle
    // finds it whole, as one error at the first link's name.
    let n = 1_000;
    let main: String = (0..n)
        .map(|i| format!("C{i} :: C{} + 1\n", (i + 1) % n))
        .collect();
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afkd".into(), main)]);
    let path: Vec<String> = (0..n).chain([0]).map(|i| format!("C{i}")).collect();
    assert_eq!(diagnostics.matches("error:").count(), 1, "{diagnostics}");
    let first = diagnostics.lines().next().unwrap();
    assert_eq!(
        first,
        format!(
            "daemon.afkd:1:1: error: constant cycle: {}",
            path.join(" -> ")
        )
    );
    // No link has a value.
    assert_eq!(values.lines().count(), n);
    assert!(values.lines().all(|line| line.ends_with("= -")), "{values}");
}

/// A chain of constants `C0` to `C{n}` that wrap one another in `form`, one per line
/// from line 1: each link is the next one wrapped (`[ C1 ]`, `{ k: C1 }`,
/// `Repo{ next: C1 }`, `{ a: [ C1 ] }[K]`), and the last is `leaf`. The struct and key
/// the forms need are declared after it.
fn wrapping(form: &str, n: usize, leaf: &str) -> String {
    let mut text: String = (0..n)
        .map(|i| {
            let next = format!("C{}", i + 1);
            let wrapped = match form {
                "list" => format!("[ {next} ]"),
                "map" => format!("{{ k: {next} }}"),
                "struct" => format!("Repo{{ next: {next} }}"),
                "nil" => format!("{{ a: [ {next} ] }}[K]"),
                _ => unreachable!("no form {form}"),
            };
            format!("C{i} :: {wrapped}\n")
        })
        .collect();
    text += &format!("C{n} :: {leaf}\n\nRepo :: struct {{ next: Repo? }}\nK :: \"b\"\n");
    text
}

/// "nesting deeper than 256" at the constant on `line`, `text`.
fn too_deep(line: usize, text: &str) -> String {
    let marks = "^".repeat(text.find(' ').unwrap());
    format!(
        "daemon.afkd:{line}:1: error: nesting deeper than 256\n{text}\n{marks}\n  \
         hint: lists, maps, structs and instances nest at most 256 deep in a constant's value \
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
        // `Repo{ next: nil }` is 2 deep itself.
        ("struct", "Repo{ next: nil }", "Repo{ next: ", "nil", " }"),
    ];
    for (form, leaf, open, inner, close) in forms {
        let leaf_depth = if form == "struct" { 2 } else { 1 };
        let shown = |depth: usize| {
            let wraps = depth - 1;
            format!("{}{inner}{}", open.repeat(wraps), close.repeat(wraps))
        };
        let links = 256 - leaf_depth;
        let (diagnostics, values) =
            on_a_2_mib_thread(vec![("daemon.afkd".into(), wrapping(form, links, leaf))]);
        assert_text(&diagnostics, "");
        let c0 = values.lines().find(|l| l.starts_with("C0 ")).unwrap();
        assert_eq!(c0, format!("C0 [C0] = {}", shown(256)), "{form}");

        let (diagnostics, values) = on_a_2_mib_thread(vec![(
            "daemon.afkd".into(),
            wrapping(form, links + 1, leaf),
        )]);
        let first = match form {
            "list" => "C0 :: [ C1 ]",
            "map" => "C0 :: { k: C1 }",
            _ => "C0 :: Repo{ next: C1 }",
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
        on_a_2_mib_thread(vec![("daemon.afkd".into(), wrapping("nil", 255, "1"))]);
    assert_text(&diagnostics, "");
    assert!(values.contains("C0 [C0] = nil\n"), "{values}");

    let first = "C0 :: { a: [ C1 ] }[K]";
    let (diagnostics, values) =
        on_a_2_mib_thread(vec![("daemon.afkd".into(), wrapping("nil", 256, "1"))]);
    assert_text(&diagnostics, &too_deep(1, first));
    assert!(values.contains("C0 [C0] = nil\n"), "{values}");

    let (diagnostics, _) =
        on_a_2_mib_thread(vec![("daemon.afkd".into(), wrapping("nil", 9_999, "1"))]);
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
    // Today's chain grew its value a level per link: 10,000 links held about 50 million
    // copied nodes and overflowed the stack. Bounded, it is one error where it crosses
    // 256, and every link above that one has no value, silently.
    for (form, leaf, wrapped) in [
        ("list", "1", "[ C{} ]"),
        ("map", "1", "{ k: C{} }"),
        ("struct", "Repo{ next: nil }", "Repo{ next: C{} }"),
    ] {
        let (diagnostics, values) =
            on_a_2_mib_thread(vec![("daemon.afkd".into(), wrapping(form, 9_999, leaf))]);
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
        text += &format!("A{i} :: {}\n", list_of(&format!("A{}", i - 1), 10));
    }
    text
}

/// "value larger than …" at the constant on `line`, `text`, past `bound`.
fn too_large(line: usize, text: &str, bound: &str) -> String {
    let marks = "^".repeat(text.find(' ').unwrap());
    format!(
        "daemon.afkd:{line}:1: error: value larger than {bound}\n{text}\n{marks}\n  \
         hint: a constant's value holds at most 100000 values and 4 MiB of text, and each \
         constant it reads counts whole\n"
    )
}

/// The value line of `name` in `values`.
fn value_line<'v>(values: &'v str, name: &str) -> &'v str {
    let lead = format!("{name} ");
    values.lines().find(|l| l.starts_with(&lead)).unwrap()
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
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afkd".into(), main)]);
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
    // `INST` reads `big`, an instance, which is evaluated while `INST` is, and `big`
    // reads `A4`, forced while `big` is. Each counts only what it reads itself: `INST`
    // copies 88,890 values (`big` whole, 11,113, and seven `A4`), and would cross the
    // bound if it paid for `big`'s 11,111 too.
    let main = format!(
        "INST :: [ big.held.items, {} ]\n\nHolder :: struct {{ items: list[list[list[list[int]]]] }}\n\
         Batch :: schema {{ held: Holder }}\n\nbig :: Batch {{\n  held Holder{{ items: A4 }}\n}}\n\n{}",
        ["A4"; 7].join(", "),
        tens(),
    );
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afkd".into(), main)]);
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
    let mut main: String = (0..18)
        .map(|i| format!("S{i} :: S{} + S{0}\n", i + 1))
        .collect();
    main += "S18 :: \"0123456789abcdef\"\nOVER :: S0 + \"✓\"\n";
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afkd".into(), main)]);
    assert_text(
        &diagnostics,
        &too_large(20, "OVER :: S0 + \"✓\"", "4 MiB of text"),
    );
    let s0 = value_line(&values, "S0");
    let text = s0.strip_prefix("S0 [S0] = ").unwrap();
    assert_eq!(text.len(), (4 << 20) + 2, "4 MiB in quotes");
    assert_eq!(text, format!("\"{}\"", "0123456789abcdef".repeat(1 << 18)));
    assert_eq!(value_line(&values, "OVER"), "OVER [OVER] = -");
}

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
        list_of("A4[0][0][0][0]", 10),
    );
    let (diagnostics, values) = on_a_2_mib_thread(vec![("daemon.afkd".into(), main)]);
    let wide = format!("WIDE :: {}", list_of("A4", 10_000));
    let first = format!("FIRST :: {}", list_of("A4[0][0][0][0]", 10));
    assert_text(
        &diagnostics,
        &(too_large(5, &wide, "100000 values") + &too_large(6, &first, "100000 values")),
    );
    assert_eq!(value_line(&values, "WIDE"), "WIDE [WIDE] = -");
    assert_eq!(value_line(&values, "FIRST"), "FIRST [FIRST] = -");
}
