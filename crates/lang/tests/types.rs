//! The type checker over real config trees (lang-v2 §2.6, §5, §6, §9.3, §14.7): every
//! §18.2 "Types" check that needs no settings schema, each as the full §18.1 text a
//! user reads, the loader's and resolver's diagnostics first.

mod support;

use std::path::Path;

use support::{assert_typecheck, config_dir, provider};

/// The main file of a tree whose package `afkd` holds the files under test.
const MAIN: (&str, &str) = ("afkd.conf", "package main\nimport \"afkd\"\n");

/// The environment §24's selfdev fixture reads.
const SELFDEV_ENV: [(&str, &str); 4] = [
    ("HOME", "/home/user"),
    ("KANBAN_API_KEY", "key"),
    ("KANBAN_TOKEN", "token"),
    ("GH_TOKEN", "ghp_x"),
];

#[test]
fn the_worked_examples_type_check_clean() {
    // §24's tree: a choice return compared with its literals, sends as statements,
    // plugin members and actions, `run.*` in interpolations, `shared.develop`, enum
    // words in settings and in `at=top`, `with git.worktree(…)`.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/selfdev");
    let installed = [provider(&root, "@test/kanban")];
    assert_typecheck(&root, &installed, &SELFDEV_ENV, "");

    let before_after = include_str!("fixtures/before_after.conf");
    let dir = config_dir(&[("afkd.conf", before_after)]);
    assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn a_choice_rejects_a_literal_outside_its_set() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/gate.conf",
            r##"package afkd

gate :: proc(phase: string) -> "blocked" | "approved" | "rejected" {
  if phase == "" { return "maybe" }
  return "approved"
}

stage :: proc() -> "staging" { return "staging" }

ship :: proc(target: "staging" | "production" | "canary") {
  $ deploy #{target}
}

plan :: proc() {
  verdict := gate("plan")
  if verdict == "blcoked" {
    fail "card unimplementable as written - see card comment"
  }
  if "aproved" in [ verdict ] {
    $ echo done
  }
  ship("prodution")
  ship(stage())
  ship("canary")
  target := "staging"
  ship(target)
  ship(verdict)
  late := verdict > "zzz"
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"afkd/gate.conf:4:27: error: "maybe" is not one of "approved" | "blocked" | "rejected"
  if phase == "" { return "maybe" }
                          ^^^^^^^
afkd/gate.conf:16:17: error: "blcoked" is not one of "approved" | "blocked" | "rejected"
  if verdict == "blcoked" {
                ^^^^^^^^^
  hint: did you mean "blocked"?
afkd/gate.conf:19:6: error: "aproved" is not one of "approved" | "blocked" | "rejected"
  if "aproved" in [ verdict ] {
     ^^^^^^^^^
  hint: did you mean "approved"?
afkd/gate.conf:22:8: error: "prodution" is not one of "canary" | "production" | "staging"
  ship("prodution")
       ^^^^^^^^^^^
  hint: did you mean "production"?
afkd/gate.conf:26:8: error: expected "canary" | "production" | "staging", found string
  ship(target)
       ^^^^^^
  note: parameter target of ship is declared here (afkd/gate.conf:10)
  hint: only a literal of the choice, or a value of the same or a narrower choice type, fits
afkd/gate.conf:27:8: error: expected "canary" | "production" | "staging", found "approved" | "blocked" | "rejected"
  ship(verdict)
       ^^^^^^^
  note: parameter target of ship is declared here (afkd/gate.conf:10)
"#,
    );
}

#[test]
fn every_expression_is_typed() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/exprs.conf",
            r##"package afkd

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
  m := name in "abc"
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
        r##"afkd/exprs.conf:7:8: error: cannot apply + to string and string
  e := name + "-suffix"
       ^^^^^^^^^^^^^^^^
  hint: build strings with interpolation: "#{a}#{b}"
afkd/exprs.conf:8:8: error: cannot apply + to int and duration
  f := n + d
       ^^^^^
afkd/exprs.conf:10:8: error: cannot apply - to string
  h := -name
       ^^^^^
afkd/exprs.conf:11:8: error: cannot apply + to list[string] and list[int]
  i := xs + [ 1 ]
       ^^^^^^^^^^
afkd/exprs.conf:13:8: error: cannot compare int with string
  k := n == name
       ^^^^^^^^^
afkd/exprs.conf:14:8: error: result values cannot be compared
  l := sh("true") == sh("false")
       ^^^^^^^^^^^^^^^^^^^^^^^^^
afkd/exprs.conf:15:16: error: in needs a list or map on the right, found string
  m := name in "abc"
               ^^^^^
afkd/exprs.conf:16:8: error: cannot order list[string]
  o := xs < xs
       ^^^^^^^
afkd/exprs.conf:17:8: error: cannot apply * to duration and int
  p := d * 2
       ^^^^^
"##,
    );
}

#[test]
fn conditions_take_bool_only() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/conds.conf",
            r##"package afkd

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
        r#"afkd/conds.conf:6:6: error: a condition is a bool, found result
  if sh("cargo test") { return }
     ^^^^^^^^^^^^^^^^
  hint: test whether it succeeded: sh("cargo test").ok
afkd/conds.conf:10:6: error: a condition is a bool, found reply(claude)
  if reply { return }
     ^^^^^
  hint: test whether it succeeded: reply.ok
afkd/conds.conf:11:6: error: a condition is a bool, found string
  if name { return }
     ^^^^
  hint: compare it: name != ""
afkd/conds.conf:12:6: error: a condition is a bool, found int
  if len(xs) { return }
     ^^^^^^^
  hint: compare it: len(xs) > 0
afkd/conds.conf:13:7: error: a condition is a bool, found string
  if !name && xs || true { return }
      ^^^^
  hint: compare it: name != ""
afkd/conds.conf:13:15: error: a condition is a bool, found list[string]
  if !name && xs || true { return }
              ^^
  hint: test its length: len(xs) > 0
"#,
    );
}

#[test]
fn coalesce_needs_an_absent_able_left_side() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/coalesce.conf",
            r##"package afkd

PORTS :: { blog: 8788, api: 8789 }
API   :: env.HOOK_API ?? "dev-hook"
PORT  :: PORTS.shop ?? 8000
BAD   :: false ?? true
MIXED :: env.HOOK_API ?? 1

hook :: proc(n: int, m: map[string]) {
  a := env["HOOK_#{n}"] ?? ""
  b := m.blog ?? "x"
  c := m["web-ui"] ?? "y"
  d := (m.api) ?? "z"
  e := env.HOOK_API ?? env.HOOK_ALT ?? "none"
  f := n ?? 3
  g := m.blog ?? 3
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"afkd/coalesce.conf:6:10: error: the left side of ?? can never be absent
BAD   :: false ?? true
         ^^^^^
  hint: ?? supplies a value for an unset env.NAME or env[name], or a missing map key m.k or m[key]
afkd/coalesce.conf:7:26: error: expected string, found int
MIXED :: env.HOOK_API ?? 1
                         ^
afkd/coalesce.conf:15:8: error: the left side of ?? can never be absent
  f := n ?? 3
       ^
  hint: ?? supplies a value for an unset env.NAME or env[name], or a missing map key m.k or m[key]
afkd/coalesce.conf:16:18: error: expected string, found int
  g := m.blog ?? 3
                 ^
"#,
    );
}

#[test]
fn lists_and_maps_share_one_type() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/lists.conf",
            r##"package afkd

MIXED  :: [ "Bash(git push *)", 3, true ]
NESTED :: [ [ 1, 2 ], [ "a" ] ]
ROOTS  :: { blog: "/srv/blog", api: 8789 }
GROWN  :: [ [ ], [ 1 ] ]

pick :: proc() -> "blog" | "api" { return "api" }

join :: proc() {
  names := [ pick(), "shop" ]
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
        r#"afkd/lists.conf:3:33: error: list items share one type: expected string, found int
MIXED  :: [ "Bash(git push *)", 3, true ]
                                ^
afkd/lists.conf:3:36: error: list items share one type: expected string, found bool
MIXED  :: [ "Bash(git push *)", 3, true ]
                                   ^^^^
afkd/lists.conf:4:23: error: list items share one type: expected list[int], found list[string]
NESTED :: [ [ 1, 2 ], [ "a" ] ]
                      ^^^^^^^
afkd/lists.conf:5:37: error: map values share one type: expected string, found int
ROOTS  :: { blog: "/srv/blog", api: 8789 }
                                    ^^^^
"#,
    );
}

#[test]
fn empty_literals_take_their_type_from_context() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/empty.conf",
            r##"package afkd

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
        r#"afkd/empty.conf:3:9: error: cannot infer the value type of an empty map
NONE :: { }
        ^^^
  hint: write it where its type is known, such as an argument or an assignment to a typed local
afkd/empty.conf:5:68: error: cannot infer the item type of an empty list
collect :: proc(xs: list[string], ~seen: map[int] = { }, ~extra := [ ]) {
                                                                   ^^^
  hint: write it where its type is known, such as an argument or an assignment to a typed local
afkd/empty.conf:6:8: error: cannot infer the item type of an empty list
  x := [ ]
       ^^^
  hint: write it where its type is known, such as an argument or an assignment to a typed local
afkd/empty.conf:9:12: error: cannot infer the item type of an empty list
  n := len([ ])
           ^^^
  hint: write it where its type is known, such as an argument or an assignment to a typed local
afkd/empty.conf:10:8: error: a scope is valid only directly after with
  m := env.vars({ })
       ^^^^^^^^^^^^^
  hint: enter it: with env.vars({ }) { … }
afkd/empty.conf:12:8: error: cannot infer the item type of an empty list
  z := [ ] + [ ]
       ^^^
  hint: write it where its type is known, such as an argument or an assignment to a typed local
"#,
    );
}

#[test]
fn interpolation_rules() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/interp.conf",
            r##"package afkd

builder :: agent(claude) {
  model   "opus"
  session "#{run.claim}"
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
  fail "#{reason}"
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"afkd/interp.conf:5:11: error: a string that is only #{run.claim} is run.claim itself
  session "#{run.claim}"
          ^^^^^^^^^^^^^^
  hint: write run.claim
afkd/interp.conf:9:12: error: cannot interpolate a list[string]
  $ echo #{repos}
           ^^^^^
  hint: #{…} takes a string, int, duration or bool
afkd/interp.conf:11:27: error: cannot interpolate a result
  builder <- "summarise #{r} and #{ports}"
                          ^
  hint: #{…} takes a string, int, duration or bool
afkd/interp.conf:11:36: error: cannot interpolate a map[int]
  builder <- "summarise #{r} and #{ports}"
                                   ^^^^^
  hint: #{…} takes a string, int, duration or bool
afkd/interp.conf:14:15: error: cannot interpolate a list[string]
    日本語のメモ: #{repos} is not text.
                    ^^^^^
  hint: #{…} takes a string, int, duration or bool
afkd/interp.conf:16:12: error: a string that is only #{reason} is reason itself
  label := "#{reason}"
           ^^^^^^^^^^^
  hint: write reason
"##,
    );
}

#[test]
fn a_plain_key_is_read_with_a_dot() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/keys.conf",
            r##"package afkd

roots :: proc(m: map[string], repo: string) {
  a := m["blog"]
  b := env["HOME"]
  c := m["web-ui"]
  d := m["#{repo}-dir"]
  e := env["HOOK_#{repo}"] ?? ""
  f := m[1]
  g := env[3]
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"afkd/keys.conf:4:10: error: a plain key is read with a dot: write m.blog
  a := m["blog"]
         ^^^^^^
afkd/keys.conf:5:12: error: a plain key is read with a dot: write env.HOME
  b := env["HOME"]
           ^^^^^^
afkd/keys.conf:9:10: error: expected string, found int
  f := m[1]
         ^
afkd/keys.conf:10:12: error: expected string, found int
  g := env[3]
           ^
"#,
    );
}

#[test]
fn fields_and_reply_kinds() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/fields.conf",
            r##"package afkd

reviewer :: agent(codex) { model "gpt-5.1-codex" }

develop :: service(manual) {
  instances 2
  on_run {
    $ notify "#{self.name} as #{develop.1.name}"
    r := sh("cargo test")
    code := r.code + r.exit
    reply := reviewer <- "review the diff"
    cost := reply.cost
    turns := reply.turns + 1
    dir := run.scrtch_dir
    read := fs.read
    copy := develop.1
    other := self.names
  }
}

ask :: proc(a: agent, prompt: string, m: map[string]) -> string {
  r := a <- prompt
  s := r.session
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
        r#"afkd/fields.conf:10:24: error: result has no field "exit"
    code := r.code + r.exit
                       ^^^^
afkd/fields.conf:12:19: error: reply(codex) has no field "cost"
    cost := reply.cost
                  ^^^^
  note: cost is a claude field
afkd/fields.conf:14:16: error: std namespace run has no member "scrtch_dir"
    dir := run.scrtch_dir
               ^^^^^^^^^^
  hint: did you mean "scratch_dir"?
afkd/fields.conf:15:13: error: fs.read is a function: call it
    read := fs.read
            ^^^^^^^
afkd/fields.conf:17:19: error: service has no field "names"
    other := self.names
                  ^^^^^
  hint: did you mean "name"?
afkd/fields.conf:23:10: error: reply has no field "session"
  s := r.session
         ^^^^^^^
  note: session is a claude and codex field
afkd/fields.conf:24:10: error: .1 selects a service's instance copy
  x := m.1
         ^
  note: this is a map[string]
"#,
    );
}

#[test]
fn resolver_and_consts_errors_are_reported_once() {
    // Each line below is one mistake the resolver or the evaluator reports; the checker
    // adds nothing to it. The last five are the checker's own, each once too.
    let root = config_dir(&[
        (
            "afkd.conf",
            r##"package main
import "shared"
import "@test/kanban"

retry :: proc(cmd: string, tries := 3) -> bool { return tries > 0 }
some_proc :: proc() { }
develop :: service(manual) { on_run { some_proc() } }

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
  c := shared.hooks.nope
  a := env.UNSET
  n := len(shared)
  p := some_proc
  q := sh
  t := fs.nope
  r := fs.read
  s := fs["x"]
}
"##,
        ),
        (
            "shared/shared.conf",
            r##"package shared

LIMIT :: 3
helper :: proc() { }
for repo in [ "blog", "api" ] {
  hooks[repo] :: "/srv/#{repo}"
}
"##,
        ),
    ]);
    let installed = [provider(root.path(), "@test/kanban")];
    assert_typecheck(
        root.path(),
        &installed,
        &[],
        r#"afkd.conf:9:6: error: a constant must be known at load: a call is not
X :: retry(1, 2, 3, 4)
     ^^^^^^^^^^^^^^^^^
  hint: a constant holds literals, other constants, env.* and run.*, operators, interpolation, lists and maps
afkd.conf:10:8: error: a constant must be known at load: service "develop" is not
Y :: [ develop ]
       ^^^^^^^
  hint: a constant holds literals, other constants, env.* and run.*, operators, interpolation, lists and maps
afkd.conf:11:6: error: a constant must be known at load: proc "some_proc" is not
Z :: some_proc
     ^^^^^^^^^
  hint: a constant holds literals, other constants, env.* and run.*, operators, interpolation, lists and maps
afkd.conf:14:8: error: package shared is not a value
  x := shared
       ^^^^^^
  hint: name one of its members, as in shared.<name>
afkd.conf:15:8: error: plugin kanban is not a value
  y := kanban
       ^^^^^^
  hint: name one of its members, as in kanban.<name>
afkd.conf:16:3: error: package shared is not a value
  shared()
  ^^^^^^
  hint: name one of its members, as in shared.<name>
afkd.conf:17:3: error: plugin kanban is not a value
  kanban()
  ^^^^^^
  hint: name one of its members, as in kanban.<name>
afkd.conf:18:8: error: package shared is not a value
  z := shared[1]
       ^^^^^^
  hint: name one of its members, as in shared.<name>
afkd.conf:19:8: error: plugin kanban is not a value
  w := kanban["a"]
       ^^^^^^
  hint: name one of its members, as in kanban.<name>
afkd.conf:20:15: error: package shared has no name "nope"
  b := shared.nope
              ^^^^
afkd.conf:21:21: error: shared.hooks has no expansion "nope"
  c := shared.hooks.nope
                    ^^^^
  note: its expansions are api, blog
afkd.conf:22:8: error: environment variable UNSET is not set
  a := env.UNSET
       ^^^^^^^^^
  hint: set it in the daemon's environment, or give a default: env.UNSET ?? "…"
afkd.conf:23:12: error: package shared is not a value
  n := len(shared)
           ^^^^^^
  hint: name one of its members, as in shared.<name>
afkd.conf:24:8: error: proc "some_proc" is not a value: call it
  p := some_proc
       ^^^^^^^^^
afkd.conf:25:8: error: prelude function "sh" is not a value: call it
  q := sh
       ^^
afkd.conf:26:11: error: std namespace fs has no member "nope"
  t := fs.nope
          ^^^^
afkd.conf:27:8: error: fs.read is a function: call it
  r := fs.read
       ^^^^^^^
afkd.conf:28:8: error: std namespace fs is not a value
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
            "afkd/settings.conf",
            r##"package afkd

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
  on_run {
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
        r#"afkd/settings.conf:14:20: error: cannot interpolate a list[string]
  work_dir "/srv/#{REPOS}"
                   ^^^^^
  hint: #{…} takes a string, int, duration or bool
"#,
    );
}

#[test]
fn templated_names_and_loops_are_typed() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/templates.conf",
            r##"package afkd

for repo in [ "blog", "api" ] {
  hooks[repo] :: service(webhook) { secret "hook-#{repo}"; on_run { sleep(1s) } }
  roots[repo] :: "/srv/#{repo}"
}
for i in 0..<"3" {
  lanes[i] :: queue
}

deploy :: proc(n: int) {
  for name, hook in hooks {
    svc.stop(hook, timeout=1m)
  }
  svc.stop(hooks.blog)
  root := roots["api"] + roots[n]
  bad := roots[[ 1 ]]
  svc.stop(roots.blog)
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
        r##"afkd/templates.conf:7:14: error: expected int, found string
for i in 0..<"3" {
             ^^^
afkd/templates.conf:16:11: error: cannot apply + to string and string
  root := roots["api"] + roots[n]
          ^^^^^^^^^^^^^^^^^^^^^^^
  hint: build strings with interpolation: "#{a}#{b}"
afkd/templates.conf:17:16: error: the index of roots[…] must be a string or an int, found list[int]
  bad := roots[[ 1 ]]
               ^^^^^
afkd/templates.conf:18:12: error: expected service, found string
  svc.stop(roots.blog)
           ^^^^^^^^^^
afkd/templates.conf:19:12: error: cannot iterate an int
  for x in n {
           ^
afkd/templates.conf:22:10: error: a range binds one name
  for i, j in 0..<n {
         ^
"##,
    );
}
