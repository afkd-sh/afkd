//! The type checker over real config trees (lang-v2 §2.6, §5, §6, §9.3, §14.7): every
//! §18.2 "Types" check that needs no settings schema, each as the full §18.1 text a
//! user reads, the loader's and resolver's diagnostics first.

mod support;

use std::path::Path;

use support::{assert_typecheck, config_dir, provider};

/// The main file of a tree whose package `apps` holds the files under test.
const MAIN: (&str, &str) = ("daemon.afkd", "\nimport \"apps\"\n");

/// The environment §24's selfdev fixture reads.
const SELFDEV_ENV: [(&str, &str); 4] = [
    ("HOME", "/home/user"),
    ("KANBAN_API_KEY", "key"),
    ("KANBAN_TOKEN", "token"),
    ("GH_TOKEN", "ghp_x"),
];

#[test]
fn the_worked_examples_type_check_clean() {
    // §24's tree: an enum return compared with its members, sends as statements,
    // plugin members and actions, `run.*` in interpolations, `shared.develop`, enum
    // words in settings and `at=.top` in code, `with git.worktree(…)`.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/selfdev");
    let installed = [provider(&root, "@test/kanban")];
    assert_typecheck(&root, &installed, &SELFDEV_ENV, "");

    let before_after = include_str!("fixtures/before_after.afkd");
    let dir = config_dir(&[("daemon.afkd", before_after)]);
    assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn every_expression_is_typed() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/exprs.afkd",
            r##"

sums :: proc(n: int, d: duration, xs: list[string], name: string) {
  a := n + 1 * 2 - n / 3
  b := d + 30s - 1m
  c := xs + [ "日本" ]
  e := name + "-suffix"
  f := n + d
  g := -d
  h := -name
  i := xs + [ 1 ]
  j := n < 3 && d >= 1m && name < "m"
  k := n == name
  l := sh("true") == sh("false")
  m := contains("abc", name)
  o := xs < xs
  p := d * 2
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"apps/exprs.afkd:8:8: error: cannot apply + to int and duration
  f := n + d
       ^^^^^
  hint: + takes two ints, two floats, two durations, two strings or two lists
apps/exprs.afkd:10:8: error: cannot apply - to string
  h := -name
       ^^^^^
  hint: - negates an int, float or duration
apps/exprs.afkd:11:8: error: cannot apply + to list[string] and list[int]
  i := xs + [ 1 ]
       ^^^^^^^^^^
  hint: + takes two ints, two floats, two durations, two strings or two lists
apps/exprs.afkd:13:8: error: cannot compare int with string
  k := n == name
       ^^^^^^^^^
  hint: compare values of one type
apps/exprs.afkd:14:8: error: core.Process_Result values cannot be compared
  l := sh("true") == sh("false")
       ^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: compare their fields one by one
apps/exprs.afkd:15:17: error: expected a list, found string
  m := contains("abc", name)
                ^^^^^
apps/exprs.afkd:16:8: error: cannot order list[string]
  o := xs < xs
       ^^^^^^^
  hint: <, <=, > and >= take ints, floats, durations and strings
apps/exprs.afkd:17:8: error: cannot apply * to duration and int
  p := d * 2
       ^^^^^
  hint: * takes two ints or two floats
"##,
    );
}

#[test]
fn strings_join_with_plus() {
    // `+` joins two strings and `+=` appends to any string place (§6.2, §7.3); `+`
    // binds tighter than `==`, and `+=` keeps a narrowed local a `string`.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/joins.afkd",
            r##"import "core:env"

BASE :: "/srv/日本"
URL  :: BASE + "/api"

join :: proc(a: string, b: string) -> string {
  return a + b
}

joins :: proc(first: string, last: string, name: string, n: int, key: string) {
  full: string = first + " " + last
  same: bool = "a" + first == last
  label := name + "-日本 🦀"
  label += " (#{n})"
  name += "\n"
  m: map[string] = { k: "v" }
  m["k"] += "x"
  m[key] += "y"
  xs: list[string] = [ "a", "b" ]
  xs[0] += "z"
  t := env.get("T")
  if t != nil {
    t += "/x"
    $ echo #{t + ""}
  }
  $ echo #{full} #{same} #{label} #{name} #{join(URL, label)} #{xs[0]}
}
"##,
        ),
    ]);
    assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn joining_takes_two_strings() {
    // Nothing converts: a mixed `+` hints one interpolated string, a `string?` side
    // its nil check, and a list side what `+` takes (§6.2).
    let dir = config_dir(&[
        MAIN,
        (
            "apps/mixed.afkd",
            r##"import "core:env"

mixed :: proc(count: int, n: int, ok: bool, xs: list[string]) {
  a := "n=" + 3
  b := "n=" + count
  c := count + "x"
  d := ok + "!"
  s := "日本"
  s += 3
  s += n
  s -= "x"
  t := env.get("T")
  u := t + "x"
  v := "a" - "b"
  w := "a" * 2
  y := [ "a" ] + "b"
  z := xs + "b"
  $ echo #{a} #{b} #{c} #{d} #{s} #{u} #{v} #{w} #{y} #{z}
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"apps/mixed.afkd:4:8: error: cannot apply + to string and int
  a := "n=" + 3
       ^^^^^^^^
  hint: write "n=3"
apps/mixed.afkd:5:8: error: cannot apply + to string and int
  b := "n=" + count
       ^^^^^^^^^^^^
  hint: write "n=#{count}"
apps/mixed.afkd:6:8: error: cannot apply + to int and string
  c := count + "x"
       ^^^^^^^^^^^
  hint: write "#{count}x"
apps/mixed.afkd:7:8: error: cannot apply + to bool and string
  d := ok + "!"
       ^^^^^^^^
  hint: write "#{ok}!"
apps/mixed.afkd:9:8: error: expected string, found int
  s += 3
       ^
  note: s is declared here (apps/mixed.afkd:8)
  hint: write "3"
apps/mixed.afkd:10:8: error: expected string, found int
  s += n
       ^
  note: s is declared here (apps/mixed.afkd:8)
  note: "n" is an int, declared here (apps/mixed.afkd:3)
  hint: interpolate it: "#{n}"
apps/mixed.afkd:11:3: error: -= needs an int, float or duration, found string
  s -= "x"
  ^
  hint: use = to replace the value
apps/mixed.afkd:13:8: error: cannot apply + to string? and string
  u := t + "x"
       ^^^^^^^
  hint: t may be nil: check it first with if t != nil { … }, or give a fallback: t ?? …
apps/mixed.afkd:14:8: error: cannot apply - to string and string
  v := "a" - "b"
       ^^^^^^^^^
  hint: - takes two ints, two floats or two durations
apps/mixed.afkd:15:8: error: cannot apply * to string and int
  w := "a" * 2
       ^^^^^^^
  hint: * takes two ints or two floats
apps/mixed.afkd:16:8: error: cannot apply + to list[string] and string
  y := [ "a" ] + "b"
       ^^^^^^^^^^^^^
  hint: + takes two ints, two floats, two durations, two strings or two lists
apps/mixed.afkd:17:8: error: cannot apply + to list[string] and string
  z := xs + "b"
       ^^^^^^^^
  hint: + takes two ints, two floats, two durations, two strings or two lists
"##,
    );
}

#[test]
fn floats_are_typed_everywhere_a_type_goes() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/floats.afkd",
            r##"

Ratio :: struct { value: float, parts: list[float] }

LIMITS :: { soft: 0.87, hard: 0.92 }

scale :: proc(x: float, ~by: float = 2.0) -> float {
  return x * by
}

floats :: proc(n: int, x: float, xs: list[float], m: map[float]) {
  a := x + 0.5 - x * 2.0 / 1_000.25
  b := -x
  c := x < 1.5 && x >= 0.0 && x == 2.0 && x != -0.5 && contains(xs, 0.5)
  d := scale(x, by = 0.5)
  e := float(n) + x
  f := int(x) + n
  r := Ratio{ value: x, parts: xs + [ 0.25 ] }
  y := x
  y += 1.5
  y -= 0.5
  $ echo #{a} #{b} #{c} #{d} #{e} #{f} #{r.value} #{y} #{xs[0]} #{m["k"] ?? 0.0} #{LIMITS["hard"]}
}
"##,
        ),
    ]);
    assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn an_int_and_a_float_never_mix() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/mixes.afkd",
            r##"

mixes :: proc(n: int, a: int, b: int, x: float) {
  p := 1 + 0.5
  q := n < 0.5
  r := 0.5 * 2
  s := a + b + 0.5
  t := (a + b) * 0.5
  u := n * (x + 0.5)
  v := int(1)
  w := float(1.5)
  z := int
  y := x
  y += 1
  k := (n +
    x)
  $ echo #{p} #{q} #{r} #{s} #{t} #{u} #{v} #{w} #{z} #{y} #{k}
}
"##,
        ),
    ]);
    let found = support::typecheck(dir.path(), &[], &[]);
    support::assert_text(
        &found,
        r##"apps/mixes.afkd:4:8: error: cannot apply + to int and float
  p := 1 + 0.5
       ^^^^^^^
  hint: write `float(1) + 0.5`
apps/mixes.afkd:5:8: error: cannot compare int with float
  q := n < 0.5
       ^^^^^^^
  hint: write `float(n) < 0.5`
apps/mixes.afkd:6:8: error: cannot apply * to float and int
  r := 0.5 * 2
       ^^^^^^^
  hint: write `0.5 * float(2)`
apps/mixes.afkd:7:8: error: cannot apply + to int and float
  s := a + b + 0.5
       ^^^^^^^^^^^
  hint: write `float(a + b) + 0.5`
apps/mixes.afkd:8:8: error: cannot apply * to int and float
  t := (a + b) * 0.5
       ^^^^^^^^^^^^^
  hint: write `float(a + b) * 0.5`
apps/mixes.afkd:9:8: error: cannot apply * to int and float
  u := n * (x + 0.5)
       ^^^^^^^^^^^^^
  hint: write `float(n) * (x + 0.5)`
apps/mixes.afkd:10:12: error: expected float, found int
  v := int(1)
           ^
  note: parameter x of int takes a float
  hint: write 1.0
apps/mixes.afkd:11:14: error: expected int, found float
  w := float(1.5)
             ^^^
  note: parameter x of float takes an int
  hint: write int(1.5), which drops the fraction
apps/mixes.afkd:12:8: error: prelude function "int" is not a value
  z := int
       ^^^
  hint: call it: int(…)
apps/mixes.afkd:14:8: error: expected float, found int
  y += 1
       ^
  note: y is declared here (apps/mixes.afkd:13)
  hint: write 1.0
apps/mixes.afkd:15:9: error: cannot apply + to int and float
  k := (n +
        ^^^
  hint: convert the int side with `float(…)`
"##,
    );

    // Each hint is valid source that type-checks clean.
    let fixed: String = found
        .lines()
        .filter_map(|line| line.strip_prefix("  hint: write `")?.strip_suffix('`'))
        .enumerate()
        .map(|(i, hint)| format!("  h{i} := {hint}\n  $ echo #{{h{i}}}\n"))
        .collect();
    assert_eq!(fixed.lines().count(), 2 * 6, "{fixed}");
    let src = format!("\nfixed :: proc(n: int, a: int, b: int, x: float) {{\n{fixed}}}\n");
    let dir = config_dir(&[MAIN, ("apps/mixes.afkd", &src)]);
    assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn conditions_take_bool_only() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/conds.afkd",
            r##"import "vendor:claude"

critic :: agent(claude) { model "opus" }

check :: proc(name: string, xs: list[string]) {
  if sh("cargo test") { return }
  reply := critic <- `
    Is this diff safe to ship? Answer yes or no.
    `
  if reply { return }
  if name { return }
  if len(xs) { return }
  if !name && xs || true { return }
  if sh("cargo test").ok && reply.ok && !(len(xs) > 0) { return }
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/conds.afkd:6:6: error: a condition is a bool, found core.Process_Result
  if sh("cargo test") { return }
     ^^^^^^^^^^^^^^^^
  hint: test whether it succeeded: sh("cargo test").ok
apps/conds.afkd:10:6: error: a condition is a bool, found claude.Reply
  if reply { return }
     ^^^^^
  hint: test whether it succeeded: reply.ok
apps/conds.afkd:11:6: error: a condition is a bool, found string
  if name { return }
     ^^^^
  hint: compare it: name != ""
apps/conds.afkd:12:6: error: a condition is a bool, found int
  if len(xs) { return }
     ^^^^^^^
  hint: compare it: len(xs) > 0
apps/conds.afkd:13:7: error: a condition is a bool, found string
  if !name && xs || true { return }
      ^^^^
  hint: compare it: name != ""
apps/conds.afkd:13:15: error: a condition is a bool, found list[string]
  if !name && xs || true { return }
              ^^
  hint: test its length: len(xs) > 0
"#,
    );
}

#[test]
fn coalesce_takes_an_optional() {
    // `PORTS.shop` and `(PORTS).api` are constant reads, checked at load and never nil,
    // whatever their parentheses. `m.blog ?? m.api` is a `string?`, which chains.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/coalesce.afkd",
            r##"import "core:env"

PORTS :: { blog: 8788, api: 8789 }
API   :: env.get("HOOK_API") ?? "dev-hook"
PORT  :: PORTS["shop"] ?? 8000
BAD   :: false ?? true
MIXED :: env.get("HOOK_API") ?? 1
LOOSE :: (PORTS)["api"] ?? 8000

hook :: proc(n: int, m: map[string]) {
  a := env.get("HOOK_#{n}") ?? ""
  b := m["blog"] ?? "x"
  c := m["web-ui"] ?? "y"
  d := (m["api"]) ?? "z"
  e := env.get("HOOK_API") ?? env.get("HOOK_ALT") ?? "none"
  f := n ?? 3
  g := m["blog"] ?? 3
  h := m["blog"] ?? m["api"] ?? "日本 none"
  i := m["blog"] ?? nil
  j := (PORTS)["api"] ?? 1
  $ echo #{a} #{b} #{c} #{d} #{e} #{h} #{LOOSE}
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/coalesce.afkd:5:10: error: the left side of ?? is never nil
PORT  :: PORTS["shop"] ?? 8000
         ^^^^^^^^^^^^^
  hint: ?? gives a fallback for a T? value (env.get(name), a map read m[k], a T? local or call)
apps/coalesce.afkd:6:10: error: the left side of ?? is never nil
BAD   :: false ?? true
         ^^^^^
  hint: ?? gives a fallback for a T? value (env.get(name), a map read m[k], a T? local or call)
apps/coalesce.afkd:7:33: error: expected string, found int
MIXED :: env.get("HOOK_API") ?? 1
                                ^
  hint: write "1"
apps/coalesce.afkd:8:10: error: the left side of ?? is never nil
LOOSE :: (PORTS)["api"] ?? 8000
         ^^^^^^^^^^^^^^
  hint: ?? gives a fallback for a T? value (env.get(name), a map read m[k], a T? local or call)
apps/coalesce.afkd:16:8: error: the left side of ?? is never nil
  f := n ?? 3
       ^
  hint: ?? gives a fallback for a T? value (env.get(name), a map read m[k], a T? local or call)
apps/coalesce.afkd:17:21: error: expected string, found int
  g := m["blog"] ?? 3
                    ^
  hint: write "3"
apps/coalesce.afkd:19:21: error: expected string, found nil
  i := m["blog"] ?? nil
                    ^^^
  hint: only a string? holds nil; a string never does
apps/coalesce.afkd:20:8: error: the left side of ?? is never nil
  j := (PORTS)["api"] ?? 1
       ^^^^^^^^^^^^^^
  hint: ?? gives a fallback for a T? value (env.get(name), a map read m[k], a T? local or call)
"#,
    );
}

#[test]
fn lists_and_maps_share_one_type() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/lists.afkd",
            r##"

MIXED  :: [ "Bash(git push *)", 3, true ]
NESTED :: [ [ 1, 2 ], [ "a" ] ]
ROOTS  :: { blog: "/srv/blog", api: 8789 }
GROWN  :: [ [ ], [ 1 ] ]

Site :: enum { blog, api }

pick :: proc() -> Site { return .api }

join :: proc() {
  names := [ pick(), .blog ]
  for name in names {
    $ echo #{name}
  }
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/lists.afkd:3:33: error: list items share one type: expected string, found int
MIXED  :: [ "Bash(git push *)", 3, true ]
                                ^
  hint: write "3"
apps/lists.afkd:3:36: error: list items share one type: expected string, found bool
MIXED  :: [ "Bash(git push *)", 3, true ]
                                   ^^^^
  hint: write "true"
apps/lists.afkd:4:23: error: list items share one type: expected list[int], found list[string]
NESTED :: [ [ 1, 2 ], [ "a" ] ]
                      ^^^^^^^
  hint: every item has the first item's type, list[int]
apps/lists.afkd:5:37: error: map values share one type: expected string, found int
ROOTS  :: { blog: "/srv/blog", api: 8789 }
                                    ^^^^
  hint: write "8789"
"#,
    );
}

#[test]
fn empty_literals_take_their_type_from_context() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/empty.afkd",
            r##"import "core:env"

NONE :: { }

collect :: proc(xs: list[string], ~seen: map[int] = { }, ~extra := [ ]) {
  x := [ ]
  xs = [ ]
  xs += [ ]
  n := len([ ])
  m := env.vars({ })
  y := xs + [ ]
  z := [ ] + [ ]
  sh("true", env={ })
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/empty.afkd:3:9: error: cannot infer the value type of an empty map
NONE :: { }
        ^^^
  hint: write it where its type is known, such as an argument or an assignment to a typed local
apps/empty.afkd:5:68: error: cannot infer the item type of an empty list
collect :: proc(xs: list[string], ~seen: map[int] = { }, ~extra := [ ]) {
                                                                   ^^^
  hint: write it where its type is known, such as an argument or an assignment to a typed local
apps/empty.afkd:6:8: error: cannot infer the item type of an empty list
  x := [ ]
       ^^^
  hint: write it where its type is known, such as an argument or an assignment to a typed local
apps/empty.afkd:9:12: error: cannot infer the item type of an empty list
  n := len([ ])
           ^^^
  hint: write it where its type is known, such as an argument or an assignment to a typed local
apps/empty.afkd:10:8: error: a core.Scope is valid only directly after with
  m := env.vars({ })
       ^^^^^^^^^^^^^
  hint: enter it: with env.vars({ }) { … }
apps/empty.afkd:12:8: error: cannot infer the item type of an empty list
  z := [ ] + [ ]
       ^^^
  hint: write it where its type is known, such as an argument or an assignment to a typed local
apps/empty.afkd:13:3: warning: the core.Process_Result that sh returns is never used
  sh("true", env={ })
  ^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
"#,
    );
}

#[test]
fn interpolation_rules() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/interp.afkd",
            r##"import "vendor:claude"

MODEL :: "opus"

builder :: agent(claude) {
  model   "#{MODEL}"
}

notify :: proc(repos: list[string], ports: map[int], attempt: int, reason: string) {
  $ echo #{repos}
  r := sh("cargo test")
  builder <- "summarise #{r} and #{ports}"
  builder <- `
    Implement task.md, try #{attempt + 1}.
    日本語のメモ: #{repos} is not text.
    `
  label := "#{reason}"
  count := "#{attempt}"
  since := "#{r.duration}"
  fail(reason)
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"apps/interp.afkd:10:12: error: cannot interpolate a list[string]
  $ echo #{repos}
           ^^^^^
  hint: #{…} takes a string, int, duration or bool
apps/interp.afkd:12:3: warning: the claude.Reply that builder <- … returns is never used
  builder <- "summarise #{r} and #{ports}"
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := builder <- … then if !r.ok { fail(r.error) }, or drop it with _ = builder <- …
apps/interp.afkd:12:27: error: cannot interpolate a core.Process_Result
  builder <- "summarise #{r} and #{ports}"
                          ^
  hint: #{…} takes a string, int, duration or bool
apps/interp.afkd:12:36: error: cannot interpolate a map[int]
  builder <- "summarise #{r} and #{ports}"
                                   ^^^^^
  hint: #{…} takes a string, int, duration or bool
apps/interp.afkd:13:3: warning: the claude.Reply that builder <- … returns is never used
  builder <- `
  ^^^^^^^^^^^^
  hint: check it, as in r := builder <- … then if !r.ok { fail(r.error) }, or drop it with _ = builder <- …
apps/interp.afkd:15:15: error: cannot interpolate a list[string]
    日本語のメモ: #{repos} is not text.
                    ^^^^^
  hint: #{…} takes a string, int, duration or bool
"##,
    );
}

#[test]
fn a_lone_interpolation_loads_for_every_type_that_interpolates() {
    // `"#{x}"` is legal whatever `x` interpolates as, in a setting and in code: for a
    // string it is redundant, not an error, and no warning marks it (§2.6, decision 159).
    let dir = config_dir(&[
        MAIN,
        (
            "apps/lone.afkd",
            r##"import "vendor:claude"

MODEL :: "opus — 日本"

Target :: enum { staging, production }

builder :: agent(claude) {
  model "#{MODEL}"
}

go :: proc(name: string, t: Target, n: int, f: float, d: duration, flag: bool) {
  label := "#{name}"
  member := "#{t}"
  count := "#{n}"
  ratio := "#{f}"
  took := "#{d}"
  yes := "#{flag}"
  $ echo #{label} #{member} #{count} #{ratio} #{took} #{yes}
}
"##,
        ),
    ]);
    assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn a_map_is_read_with_brackets_in_code() {
    // Any key, an identifier one too, in a proc, a slot, a constant and a setting; a
    // write and an update. Only the int key is an error.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/keys.afkd",
            r##"import "core"; import "core:manual"

SITES :: {
  blog:     { dir: "/srv/ブログ 📝" },
  "web-ui": { dir: "web/ui" },
}
BLOG_DIR :: SITES["blog"]["dir"]

Target :: schema { dir: string }

blog :: Target {
  dir SITES["blog"]["dir"]
}

need :: proc(s: string) {
  $ echo #{s}
}

roots :: proc(m: map[string], repo: string) {
  a := m["blog"]
  c := m["web-ui"]
  d := m["#{repo}-dir"]
  need(SITES["blog"]["dir"])
  need(BLOG_DIR)
  m["blog"] = "x"
  m["n"] += "y"
  $ echo #{a ?? ""} #{c ?? ""} #{d ?? ""} #{m["blog"] ?? "—"}
  f := m[1]
}

site :: service(manual) {
  work_dir SITES["blog"]["dir"]
  on_run(run: core.Run) {
    need(SITES["web-ui"]["dir"])
  }
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/keys.afkd:28:10: error: expected string, found int
  f := m[1]
         ^
  hint: write "1"
"#,
    );
}

#[test]
fn a_dot_in_a_package_constant_is_reported_in_its_own_file() {
    // A path in one file whose head types another file's constant or default reports
    // that declaration's dots there, once, never in the reading path.
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r##"import "pkg"

reads :: proc() {
  x := pkg.BASE
  y := (pkg.BASE)
  g := pkg.go
  $ echo #{pkg.BASE} #{x} #{y}
  g("日本 ✓")
}
"##,
        ),
        (
            "pkg/consts.afkd",
            r##"
OTHER :: { a: { b: "/srv/日本" } }
BASE :: OTHER.a.b

go :: proc(d: string = OTHER.a.b) {
  $ echo #{d}
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"pkg/consts.afkd:3:9: error: a map key is read with brackets
BASE :: OTHER.a.b
        ^^^^^^^^^
  hint: write OTHER["a"]["b"]
pkg/consts.afkd:5:24: error: a map key is read with brackets
go :: proc(d: string = OTHER.a.b) {
                       ^^^^^^^^^
  hint: write OTHER["a"]["b"]
"#,
    );
}

#[test]
fn a_dot_on_a_map_in_code_is_an_error_whose_hint_brackets_the_path() {
    // A read gives one error per path, over the whole path, whose hint brackets every
    // map key along it; a write gives one per target. A settings line keeps the dot.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/dots.afkd",
            r##"import "core"; import "core:env"; import "core:webhook"

SITES :: {
  blog:     { dir: "/srv/ブログ 📝" },
  "web-ui": { dir: "web/ui" },
}
X :: SITES.blog.dir

Cfg :: struct { name: string, ports: map[int] }

Target :: schema { dir: string = SITES.blog.dir }

blog :: Target {
  dir SITES.blog.dir
}

go :: proc(d: string = SITES.blog.dir) {
  $ echo #{d}
}

split :: proc(s: string) -> (string, string) {
  return s, s
}

mk :: proc(s: string?) -> Cfg {
  return Cfg{ name: s ?? "", ports: {} }
}

reads :: proc(m: map[string], ports: map[int], cfg: Cfg, cm: map[string], line: string) {
  a := m.blog
  p := ports.web ?? 8080
  b := SITES.blog.dir
  c := SITES["web-ui"].dir
  e := (SITES.blog).dir
  g := (SITES
    .blog
    .dir)
  ui := (SITES
    ["web-ui"]
    .dir)
  $ echo #{SITES.blog.dir}
  h := cfg.ports.web
  LOCAL :: SITES.blog.dir
  mm := { a: { b: "日本 ✓" } }
  n1 := mm.a.b
  n2 := mm["a"].b
  q := ports[cm.name] ?? 0
  v := env[cm.name]
  w := mk(m.a).name
  m.b = "v"
  m.n += "x"
  grid := { row: [ 1, 2 ] }
  grid.row[1] = 5
  head := ""
  head, cm.k = split(line)
}

hook :: service(webhook) {
  secret   "0123456789abcdef0123456789abcdef"
  work_dir SITES.blog.dir
  on_run(run: core.Run, request: webhook.Request) {
    host := request.headers.host ?? ""
    $ echo #{host}
  }
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/dots.afkd:7:6: error: a map key is read with brackets
X :: SITES.blog.dir
     ^^^^^^^^^^^^^^
  hint: write SITES["blog"]["dir"]
apps/dots.afkd:11:34: error: a map key is read with brackets
Target :: schema { dir: string = SITES.blog.dir }
                                 ^^^^^^^^^^^^^^
  hint: write SITES["blog"]["dir"]
apps/dots.afkd:17:24: error: a map key is read with brackets
go :: proc(d: string = SITES.blog.dir) {
                       ^^^^^^^^^^^^^^
  hint: write SITES["blog"]["dir"]
apps/dots.afkd:30:8: error: a map key is read with brackets
  a := m.blog
       ^^^^^^
  hint: write m["blog"]
apps/dots.afkd:31:8: error: a map key is read with brackets
  p := ports.web ?? 8080
       ^^^^^^^^^
  hint: write ports["web"]
apps/dots.afkd:32:8: error: a map key is read with brackets
  b := SITES.blog.dir
       ^^^^^^^^^^^^^^
  hint: write SITES["blog"]["dir"]
apps/dots.afkd:33:8: error: a map key is read with brackets
  c := SITES["web-ui"].dir
       ^^^^^^^^^^^^^^^^^^^
  hint: write SITES["web-ui"]["dir"]
apps/dots.afkd:34:8: error: a map key is read with brackets
  e := (SITES.blog).dir
       ^^^^^^^^^^^^^^^^
  hint: write (SITES["blog"])["dir"]
apps/dots.afkd:35:9: error: a map key is read with brackets
  g := (SITES
        ^^^^^
  hint: write SITES["blog"]["dir"]
apps/dots.afkd:38:10: error: a map key is read with brackets
  ui := (SITES
         ^^^^^
  hint: write SITES["web-ui"]["dir"]
apps/dots.afkd:41:12: error: a map key is read with brackets
  $ echo #{SITES.blog.dir}
           ^^^^^^^^^^^^^^
  hint: write SITES["blog"]["dir"]
apps/dots.afkd:42:8: error: a map key is read with brackets
  h := cfg.ports.web
       ^^^^^^^^^^^^^
  hint: write cfg.ports["web"]
apps/dots.afkd:43:12: error: a map key is read with brackets
  LOCAL :: SITES.blog.dir
           ^^^^^^^^^^^^^^
  hint: write SITES["blog"]["dir"]
apps/dots.afkd:45:9: error: a map key is read with brackets
  n1 := mm.a.b
        ^^^^^^
  hint: write mm["a"]["b"]
apps/dots.afkd:46:9: error: cannot read .b of a map[string]?, which may be nil
  n2 := mm["a"].b
        ^^^^^^^^^
  hint: copy it into a local and check that: x := mm["a"], then if x != nil { … }
apps/dots.afkd:47:14: error: a map key is read with brackets
  q := ports[cm.name] ?? 0
             ^^^^^^^
  hint: write cm["name"]
apps/dots.afkd:48:8: error: env[…] is now env.get(…)
  v := env[cm.name]
       ^^^^^^^^^^^^
  hint: write env.get(cm.name)
apps/dots.afkd:48:12: error: a map key is read with brackets
  v := env[cm.name]
           ^^^^^^^
  hint: write cm["name"]
apps/dots.afkd:49:11: error: a map key is read with brackets
  w := mk(m.a).name
          ^^^
  hint: write m["a"]
apps/dots.afkd:50:3: error: a map key is read with brackets
  m.b = "v"
  ^^^
  hint: write m["b"] = "v"
apps/dots.afkd:51:3: error: a map key is read with brackets
  m.n += "x"
  ^^^
  hint: write m["n"] += "x"
apps/dots.afkd:53:3: error: a map key is read with brackets
  grid.row[1] = 5
  ^^^^^^^^^^^
  hint: write grid["row"][1] = 5
apps/dots.afkd:55:9: error: a map key is read with brackets
  head, cm.k = split(line)
        ^^^^
  hint: write cm["k"]
apps/dots.afkd:62:13: error: a map key is read with brackets
    host := request.headers.host ?? ""
            ^^^^^^^^^^^^^^^^^^^^
  hint: write request.headers["host"]
"#,
    );
}

#[test]
fn env_index_is_now_env_get() {
    // `env[…]` is an error whose hint writes the same name as `env.get(…)`, under the
    // name the file binds `core:env` as; the read it meant is a `string?`, so nothing
    // after it is reported again.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/keys.afkd",
            r##"import "core:env"

HOME_DIR :: env["HOME"] ?? "/root"

roots :: proc(repo: string) {
  b := env["HOME"]
  e := env["HOOK_#{repo}"] ?? ""
  g := env[3]
  $ echo #{b ?? "-"} #{e}
}
"##,
        ),
        (
            "apps/aliased.afkd",
            r##"import "core:env" as e

hook :: proc(repo: string) {
  h := e["HOOK_#{repo}_日本"]
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/aliased.afkd:4:8: error: e[…] is now e.get(…)
  h := e["HOOK_#{repo}_日本"]
       ^^^^^^^^^^^^^^^^^^^^^^
  hint: write e.get("HOOK_#{repo}_日本")
apps/keys.afkd:3:13: error: env[…] is now env.get(…)
HOME_DIR :: env["HOME"] ?? "/root"
            ^^^^^^^^^^^
  hint: write env.get("HOME")
apps/keys.afkd:6:8: error: env[…] is now env.get(…)
  b := env["HOME"]
       ^^^^^^^^^^^
  hint: write env.get("HOME")
apps/keys.afkd:7:8: error: env[…] is now env.get(…)
  e := env["HOOK_#{repo}"] ?? ""
       ^^^^^^^^^^^^^^^^^^^
  hint: write env.get("HOOK_#{repo}")
apps/keys.afkd:8:8: error: env[…] is now env.get(…)
  g := env[3]
       ^^^^^^
  hint: write env.get(3)
apps/keys.afkd:8:12: error: expected string, found int
  g := env[3]
           ^
  hint: write "3"
"#,
    );
}

#[test]
fn env_name_is_now_env_get() {
    // `env.NAME` is an error at every site, whose hint writes `env.get("NAME")` under the
    // name the file binds `core:env` as. The read has no type, so nothing after it is
    // reported again: not unset, not never nil, not a cascade; and set or not, the
    // diagnostics are the same.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/reads.afkd",
            r##"import "core"; import "core:env"; import "core:manual"

HOME_DIR :: env.HOME
CARGO    :: "#{env.HOME}/.cargo/ — 日本 ✓"
FALLBACK :: env.HOME ?? "/root"
CHAINED  :: env.get("A") ?? env.B ?? "x"

work :: service(manual) {
  work_dir env.HOME
  on_run(run: core.Run) {
    h := env.HOME
    LOCAL :: env.HOME
    $ echo #{h} #{LOCAL} #{HOME_DIR} #{CARGO} #{FALLBACK} #{CHAINED}
  }
}
"##,
        ),
        (
            "apps/aliased.afkd",
            r##"import "core:env" as e

TOKEN :: e.GH_TOKEN ?? "none"
"##,
        ),
    ]);
    let expected = r##"apps/aliased.afkd:3:10: error: e.GH_TOKEN is now e.get("GH_TOKEN")
TOKEN :: e.GH_TOKEN ?? "none"
         ^^^^^^^^^^
  hint: write e.get("GH_TOKEN")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
apps/reads.afkd:3:13: error: env.HOME is now env.get("HOME")
HOME_DIR :: env.HOME
            ^^^^^^^^
  hint: write env.get("HOME")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
apps/reads.afkd:4:16: error: env.HOME is now env.get("HOME")
CARGO    :: "#{env.HOME}/.cargo/ — 日本 ✓"
               ^^^^^^^^
  hint: write env.get("HOME")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
apps/reads.afkd:5:13: error: env.HOME is now env.get("HOME")
FALLBACK :: env.HOME ?? "/root"
            ^^^^^^^^
  hint: write env.get("HOME")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
apps/reads.afkd:6:29: error: env.B is now env.get("B")
CHAINED  :: env.get("A") ?? env.B ?? "x"
                            ^^^^^
  hint: write env.get("B")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
apps/reads.afkd:9:12: error: env.HOME is now env.get("HOME")
  work_dir env.HOME
           ^^^^^^^^
  hint: write env.get("HOME")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
apps/reads.afkd:11:10: error: env.HOME is now env.get("HOME")
    h := env.HOME
         ^^^^^^^^
  hint: write env.get("HOME")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
apps/reads.afkd:12:14: error: env.HOME is now env.get("HOME")
    LOCAL :: env.HOME
             ^^^^^^^^
  hint: write env.get("HOME")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
"##;
    assert_typecheck(dir.path(), &[], &[], expected);
    assert_typecheck(dir.path(), &[], &[("HOME", "/home/ユーザー ✓")], expected);
}

#[test]
fn env_get_is_an_optional_string_at_every_site() {
    // A read may be unset, so it is a `string?` wherever it is written: a `string` asks
    // for a fallback or a nil check, and the name it reads is a string.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/reads.afkd",
            r##"import "core:env"

TOKEN :: env.get("GH_TOKEN")
NEEDS :: TOKEN + "/x"
OK    :: env.get("GH_TOKEN") ?? "none"

reads :: proc(repo: string, label: string = env.get("LABEL") ?? "ラベル") {
  x: string = env.get("A")
  y: string = env.get("A") ?? "d"
  h := env.get("HOOK_#{repo}")
  if h != nil {
    $ curl -fsS #{h}
  }
  n := env.get(3)
  m := env.get("A") ?? 1
  $ echo #{x} #{y} #{n ?? ""} #{OK} #{label}
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/reads.afkd:4:10: error: cannot apply + to string? and string
NEEDS :: TOKEN + "/x"
         ^^^^^^^^^^^^
  hint: TOKEN may be nil: check it first with if TOKEN != nil { … }, or give a fallback: TOKEN ?? …
apps/reads.afkd:8:15: error: expected string, found string?
  x: string = env.get("A")
              ^^^^^^^^^^^^
  note: local x is declared here (apps/reads.afkd:8)
  hint: env.get("A") may be nil: give a fallback with env.get("A") ?? …, or copy it into a local and check that: x := env.get("A"), then if x != nil { … }
apps/reads.afkd:14:16: error: expected string, found int
  n := env.get(3)
               ^
  note: parameter name of env.get takes a string
  hint: write "3"
apps/reads.afkd:15:24: error: expected string, found int
  m := env.get("A") ?? 1
                       ^
  hint: write "1"
"#,
    );
}

#[test]
fn fields_and_reply_kinds() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/fields.afkd",
            r##"import "core"; import "core:fs"; import "core:manual"; import "vendor:codex"

reviewer :: agent(codex) { model "gpt-5.1-codex" }

develop :: service(manual) {
  instances 2
  on_run(run: core.Run) {
    $ notify "#{self.name} as #{develop.1.name}"
    r := sh("cargo test")
    code := r.code + r.exit
    reply := reviewer <- "review the diff"
    cost := reply.cost
    turns := reply.turns + 1
    dir := fs.scrtch_dir
    read := fs.read_file
    copy := develop.1
    other := self.names
  }
}

ask :: proc(a: codex.Agent, prompt: string, m: map[string]) -> string {
  r := a <- prompt
  s := r.cost
  x := m.1
  return r.text
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/fields.afkd:10:24: error: core.Process_Result has no field "exit"
    code := r.code + r.exit
                       ^^^^
  hint: its fields are ok, code, stdout, stderr, error and duration
apps/fields.afkd:12:19: error: codex.Reply has no field "cost"
    cost := reply.cost
                  ^^^^
  note: cost is a field of claude.Reply
  hint: read it from a claude.Reply
apps/fields.afkd:14:15: error: std namespace fs has no member "scrtch_dir"
    dir := fs.scrtch_dir
              ^^^^^^^^^^
  hint: its members are read_file, write_file, is_file, is_dir, exists, make_dir, remove_file and remove_dir
apps/fields.afkd:15:13: error: fs.read_file is a function
    read := fs.read_file
            ^^^^^^^^^^^^
  hint: call it: fs.read_file(…)
apps/fields.afkd:17:19: error: core.Service has no field "names"
    other := self.names
                  ^^^^^
  hint: did you mean "name"?
apps/fields.afkd:23:10: error: codex.Reply has no field "cost"
  s := r.cost
         ^^^^
  note: cost is a field of claude.Reply
  hint: read it from a claude.Reply
apps/fields.afkd:24:10: error: .1 selects a service's instance copy
  x := m.1
         ^
  note: this is a map[string]
  hint: drop .1
"#,
    );
}

#[test]
fn resolver_and_consts_errors_are_reported_once() {
    // Each line below is one mistake the resolver or the evaluator reports; the checker
    // adds nothing to it. The last five are the checker's own, each once too.
    let root = config_dir(&[
        (
            "daemon.afkd",
            r##"import "core"; import "core:env"; import "core:fs"; import "core:manual"
import "shared"
import "@test/kanban"

retry :: proc(cmd: string, tries := 3) -> bool { return tries > 0 }
some_proc :: proc() { }
develop :: service(manual) { on_run(run: core.Run) { some_proc() } }

X :: retry(1, 2, 3, 4)
Y :: [ develop ]
Z :: some_proc

values :: proc() {
  x := shared
  y := kanban
  shared()
  kanban()
  z := shared[1]
  w := kanban["a"]
  b := shared.nope
  a := env.get
  n := len(shared)
  p := some_proc
  q := sh
  t := fs.nope
  r := fs.read_file
  s := fs["x"]
}
"##,
        ),
        (
            "shared/shared.afkd",
            r##"

LIMIT :: 3
helper :: proc() { }
"##,
        ),
    ]);
    let installed = [provider(root.path(), "@test/kanban")];
    assert_typecheck(
        root.path(),
        &installed,
        &[],
        r#"daemon.afkd:9:6: error: a constant must be known at load: a call is not
X :: retry(1, 2, 3, 4)
     ^^^^^^^^^^^^^^^^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
daemon.afkd:10:8: error: a constant must be known at load: service "develop" is not
Y :: [ develop ]
       ^^^^^^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
daemon.afkd:14:8: error: package shared is not a value
  x := shared
       ^^^^^^
  hint: name one of its members, as in shared.<name>
daemon.afkd:15:8: error: plugin kanban is not a value
  y := kanban
       ^^^^^^
  hint: name one of its members, as in kanban.<name>
daemon.afkd:16:3: error: package shared is not a value
  shared()
  ^^^^^^
  hint: name one of its members, as in shared.<name>
daemon.afkd:17:3: error: plugin kanban is not a value
  kanban()
  ^^^^^^
  hint: name one of its members, as in kanban.<name>
daemon.afkd:18:8: error: package shared is not a value
  z := shared[1]
       ^^^^^^
  hint: name one of its members, as in shared.<name>
daemon.afkd:19:8: error: plugin kanban is not a value
  w := kanban["a"]
       ^^^^^^
  hint: name one of its members, as in kanban.<name>
daemon.afkd:20:15: error: package shared has no name "nope"
  b := shared.nope
              ^^^^
daemon.afkd:22:12: error: package shared is not a value
  n := len(shared)
           ^^^^^^
  hint: name one of its members, as in shared.<name>
daemon.afkd:21:8: error: env.get is a function
  a := env.get
       ^^^^^^^
  hint: call it: env.get(…)
daemon.afkd:24:8: error: prelude function "sh" is not a value
  q := sh
       ^^
  hint: call it: sh(…)
daemon.afkd:25:11: error: std namespace fs has no member "nope"
  t := fs.nope
          ^^^^
  hint: its members are read_file, write_file, is_file, is_dir, exists, make_dir, remove_file and remove_dir
daemon.afkd:26:8: error: fs.read_file is a function
  r := fs.read_file
       ^^^^^^^^^^^^
  hint: call it: fs.read_file(…)
daemon.afkd:27:8: error: std namespace fs is not a value
  s := fs["x"]
       ^^
  hint: name one of its members, as in fs.<name>
"#,
    );
}

#[test]
fn settings_values_are_typed() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/settings.afkd",
            r##"import "core"; import "core:monthly"; import "vendor:claude"

REPOS :: [ "blog", "api" ]

reviewer :: agent(claude) {
  effort high
  skills [ ]
  tools  [ "Bash", "Read" ]
  deny   REPOS
}

nightly :: service(monthly) {
  day      [ 1, 15, last ]; at [ "02:30" ]
  work_dir "/srv/#{REPOS}"
  env { }
  on_run(run: core.Run) {
    $ echo nightly
  }
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/settings.afkd:14:20: error: cannot interpolate a list[string]
  work_dir "/srv/#{REPOS}"
                   ^^^^^
  hint: #{…} takes a string, int, duration or bool
"#,
    );
}

#[test]
fn loops_are_typed() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/loops.afkd",
            r##"import "core"; import "core:daemon"

ROOTS :: { blog: "/srv/blog", "日本": "/srv/日本 ✓" }

deploy :: proc(n: int, site: core.Service) {
  for i in 0..<"3" {
    $ echo #{i}
  }
  for name, root in ROOTS {
    $ echo #{name} #{root}
    daemon.stop(root)
  }
  for x in n {
    $ echo #{x}
  }
  for i, j in 0..<n {
    $ echo #{i}
  }
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/loops.afkd:6:16: error: expected int, found string
  for i in 0..<"3" {
               ^^^
  hint: write 3 without quotes
apps/loops.afkd:11:5: warning: the daemon.Error? that daemon.stop returns is never used
    daemon.stop(root)
    ^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.stop(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.stop(…)
apps/loops.afkd:11:17: error: expected core.Service, found string
    daemon.stop(root)
                ^^^^
  note: parameter s of daemon.stop takes a core.Service
  note: "root" is a string, declared here (apps/loops.afkd:9)
apps/loops.afkd:13:12: error: cannot iterate an int
  for x in n {
           ^
  hint: a for iterates a list, a map or a range such as 0..<n
apps/loops.afkd:16:10: error: a range binds one name
  for i, j in 0..<n {
         ^
  hint: bind one name: for i in …
"#,
    );
}
