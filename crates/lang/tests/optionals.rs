//! Optional types and `nil` through the type checker (lang-v2 §5.7, §6.3, §6.4, §6.5,
//! §7.4): `T?`, where `nil` may stand, narrowing with `!= nil` and `== nil`, `??`, and
//! the map and `env[name]` reads that are `T?`. Each load error is the full §18.1 text a
//! user reads, the parser's and resolver's diagnostics first.

mod support;

use support::{assert_typecheck, config_dir};

const CHECK: &str = r#"
Problem :: struct { reason: string, hint: string? }

check :: proc(path: string) -> (int, Problem?) {
  if !fs.is_file(path) {
    return 0, Problem{ reason: "日本 missing", hint: nil }
  }
  return 1, nil
}
"#;

/// Asserts that the entry file, `src` with [`CHECK`] appended, type-checks to exactly
/// `expected`, with `HOME` set and nothing else. `CHECK`'s `import "core:fs"` joins
/// `src`'s first line, its import line or a blank one, so `src` keeps its line numbers.
#[track_caller]
fn assert_main(src: &str, expected: &str) {
    let (first, rest) = src.split_once('\n').unwrap_or((src, ""));
    let first = match first {
        "" => "import \"core:fs\"".to_string(),
        imports if imports.contains("\"core:fs\"") => imports.to_string(),
        imports => format!("{imports}; import \"core:fs\""),
    };
    let src = format!("{first}\n{rest}{CHECK}");
    let dir = config_dir(&[("daemon.afkd", &src)]);
    assert_typecheck(dir.path(), &[], &[("HOME", "/home/ünï")], expected);
}

#[test]
fn the_cards_example_checks_clean() {
    assert_main(
        r##"import "core:env"
SITES :: { blog: { dir: "/srv/日本 blog" }, "web-ui": { dir: "/srv/ui" } }

named :: proc(name: string?, ~fallback: string? = nil) -> string {
  return name ?? fallback ?? "unnamed"
}

go :: proc(p: string, name: string?, hooks: map[string], key: string) {
  n, problem := check(p)
  if problem != nil {
    fail "#{problem.reason}"
  }
  label := name ?? "unnamed"
  $ echo #{n} #{label} #{env.HOME} "#{env.HOME}/x"
  api := env.HOOK_API ?? "dev-hook"
  h := env[key]
  if h != nil {
    $ echo #{h}
  }
  k := hooks.k
  if k != nil {
    $ echo #{k}
  }
  ui := hooks["web-ui"]
  if ui == nil {
    return
  }
  $ echo #{ui} #{api} #{SITES.blog.dir} #{SITES["web-ui"].dir}
  maybes := [ name, nil, "x" ]
  table := { a: name, b: nil }
  first := maybes[0] ?? table.a ?? "—"
  $ echo #{first} #{named(nil)} #{named(name, fallback="ラベル")}
}
"##,
        "",
    );
}

#[test]
fn reading_a_field_of_an_optional_needs_the_check() {
    assert_main(
        r##"
go :: proc(p: string) {
  n, problem := check(p)
  $ echo #{n} #{problem.reason}
}
"##,
        r##"daemon.afkd:4:17: error: cannot read .reason of a Problem?, which may be nil
  $ echo #{n} #{problem.reason}
                ^^^^^^^^^^^^^^
  hint: check it first: if problem != nil { … problem.reason … }
"##,
    );
}

#[test]
fn nil_passed_to_a_plain_string_is_an_error() {
    assert_main(
        r##"
greet :: proc(s: string) {
  $ echo "こんにちは #{s}"
}

go :: proc() {
  greet(nil)
}
"##,
        r##"daemon.afkd:7:9: error: expected string, found nil
  greet(nil)
        ^^^
  note: parameter s of greet is declared here (daemon.afkd:2)
  hint: declare s: string? to take nil, then check it with if s != nil { … }
"##,
    );
}

#[test]
fn a_bare_nil_local_has_no_type() {
    assert_main(
        r##"
go :: proc() {
  last := nil
  $ echo #{last}
  last = "日本"
}
"##,
        r##"daemon.afkd:3:11: error: nil has no type of its own
  last := nil
          ^^^
  hint: last := takes its type from its value: start last from a T? (a T? parameter, a proc that returns T?, env[name], a map read m[k]), then check it with if last != nil { … } or read it with last ?? …
"##,
    );
}

#[test]
fn narrowing_follows_the_condition() {
    // `else`, `&&`, `||`, `!` and an `if` that returns or fails all narrow; only the read
    // after an `if` that does not end, and the one after the checked block, are errors.
    assert_main(
        r##"
narrow :: proc(a: string?, b: string?, c: string?, d: bool?) {
  if a == nil {
    $ echo none
  } else if len(a) > 0 {
    $ echo #{a}
  }
  if a != nil && len(a) > 1 {
    $ echo #{a}
  }
  if a == nil || len(a) > 2 {
    $ echo short
  }
  if !(a == nil) {
    $ echo #{a}
  }
  if b == nil || c == nil {
    return
  }
  $ echo #{b} #{c}
  if d == nil {
    fail "no d — 日本"
  }
  if d {
    $ echo yes
  }
  if a == nil {
    $ echo nope
  }
  $ echo #{a}
  if a != nil {
    $ echo #{a}
  }
  $ echo #{a}
}
"##,
        r##"daemon.afkd:30:12: error: cannot interpolate a string?
  $ echo #{a}
           ^
  hint: a may be nil: #{a ?? "…"}, or check it first: if a != nil { … }
daemon.afkd:34:12: error: cannot interpolate a string?
  $ echo #{a}
           ^
  hint: a may be nil: #{a ?? "…"}, or check it first: if a != nil { … }
"##,
    );
}

#[test]
fn reassignment_ends_narrowing() {
    // `x = …` ends it from there on, a loop that assigns `n` ends it in the whole loop, and
    // `n += 1` keeps it; a field written through a narrowed local is fine, and one through
    // an unchecked one is the nil error, not "read-only".
    assert_main(
        r##"
Box :: struct { label: string }

maybe :: proc() -> string? {
  return nil
}

again :: proc(x: string?, n: int?, box: Box?, other: Box?) {
  if x != nil {
    $ echo #{x}
    x = maybe()
    $ echo #{x}
  }
  if n == nil {
    return
  }
  n += 1
  $ echo #{n}
  for i in 0..<3 {
    $ echo #{n}
    n = i
  }
  if box != nil {
    box.label = "ラベル"
  }
  other.label = "x"
}
"##,
        r##"daemon.afkd:12:14: error: cannot interpolate a string?
    $ echo #{x}
             ^
  hint: x may be nil: #{x ?? "…"}, or check it first: if x != nil { … }
daemon.afkd:20:14: error: cannot interpolate an int?
    $ echo #{n}
             ^
  hint: n may be nil: #{n ?? "…"}, or check it first: if n != nil { … }
daemon.afkd:26:3: error: cannot read .label of a Box?, which may be nil
  other.label = "x"
  ^^^^^^^^^^^
  hint: check it first: if other != nil { … other.label … }
"##,
    );
}

#[test]
fn a_field_path_is_not_narrowed() {
    assert_main(
        r##"
Inner :: struct { c: string }
Outer :: struct { b: Inner? }

narrow_path :: proc(a: Outer) {
  if a.b != nil {
    $ echo #{a.b.c}
  }
  b := a.b
  if b != nil {
    $ echo #{b.c}
  }
}
"##,
        r##"daemon.afkd:7:14: error: cannot read .c of an Inner?, which may be nil
    $ echo #{a.b.c}
             ^^^^^
  hint: copy it into a local and check that: x := a.b, then if x != nil { … }
"##,
    );
}

#[test]
fn optionals_fit_one_way() {
    // A `T` fits a `T?` (`branch: s`); a `T?` fits no `T`, as a field, a list item, an
    // argument and a return. A `map[string?]`'s read is a `string?`, never `string??`.
    assert_main(
        r##"
Repo :: struct { path: string, branch: string? }

names :: proc(xs: list[string]) {
  $ echo #{len(xs)}
}

takes :: proc(s: string) {
  $ echo #{s}
}

fit :: proc(s: string, m: map[string?]) -> string {
  maybe := m.k
  r := Repo{ path: maybe, branch: s }
  names([ s, m.a ])
  takes(m.k)
  $ echo #{r.path}
  return m["web-ui"]
}
"##,
        r##"daemon.afkd:14:20: error: expected string, found string?
  r := Repo{ path: maybe, branch: s }
                   ^^^^^
  note: field path of Repo is declared here (daemon.afkd:2)
  note: "maybe" is a string?, declared here (daemon.afkd:13)
  hint: maybe may be nil: check it first with if maybe != nil { … }, or give a fallback: maybe ?? …
daemon.afkd:15:14: error: expected string, found string?
  names([ s, m.a ])
             ^^^
  hint: m.a may be nil: give a fallback with m.a ?? …, or copy it into a local and check that: x := m.a, then if x != nil { … }
daemon.afkd:16:9: error: expected string, found string?
  takes(m.k)
        ^^^
  note: parameter s of takes is declared here (daemon.afkd:8)
  hint: m.k may be nil: give a fallback with m.k ?? …, or copy it into a local and check that: x := m.k, then if x != nil { … }
daemon.afkd:18:10: error: expected string, found string?
  return m["web-ui"]
         ^^^^^^^^^^^
  note: fit returns string (daemon.afkd:12)
  hint: m["web-ui"] may be nil: give a fallback with m["web-ui"] ?? …, or copy it into a local and check that: x := m["web-ui"], then if x != nil { … }
"##,
    );
}

#[test]
fn nil_compares_only_with_an_optional() {
    assert_main(
        r##"
Node :: struct { name: string, next: Node? }

compare :: proc(s: string, maybe: string?, a: Node, b: Node) {
  if s == nil || nil == nil {
    $ echo never
  }
  if maybe == s || "日本" == maybe || maybe != nil || a == b || a.next == nil {
    $ echo fine
  }
}
"##,
        r##"daemon.afkd:5:6: error: s is a string, which is never nil
  if s == nil || nil == nil {
     ^^^^^^^^
  hint: only a T? may be nil, and a string always holds a value: drop the comparison
daemon.afkd:5:18: error: nil compared with nil
  if s == nil || nil == nil {
                 ^^^^^^^^^^
  hint: compare a T? value with nil: if x != nil { … }
"##,
    );
}

#[test]
fn coalesce_takes_an_optional_or_an_unset_env_name() {
    assert_main(
        r##"import "core:env"
takes :: proc(s: string) {
  $ echo #{s}
}

chain :: proc(a: string?, b: string?, m: map[int], key: string) {
  takes(a ?? b ?? "c")
  takes(a ?? b)
  takes(env.UNSET_NAME ?? "フォールバック")
  takes(env[key] ?? "")
  x := a ?? nil
  y := m.k ?? "3"
  z := key ?? "k"
}
"##,
        r##"daemon.afkd:8:9: error: expected string, found string?
  takes(a ?? b)
        ^^^^^^
  note: parameter s of takes is declared here (daemon.afkd:2)
  hint: a ?? b may be nil: give a fallback with a ?? b ?? …, or copy it into a local and check that: x := a ?? b, then if x != nil { … }
daemon.afkd:11:13: error: expected string, found nil
  x := a ?? nil
            ^^^
  hint: only a string? holds nil; a string never does
daemon.afkd:12:15: error: expected int, found string
  y := m.k ?? "3"
              ^^^
  hint: write 3 without quotes
daemon.afkd:13:8: error: the left side of ?? is never nil
  z := key ?? "k"
       ^^^
  hint: ?? gives a fallback for a T? value (env[name], a map read m[k], a T? local or call), or an unset env.NAME
"##,
    );
}

#[test]
fn optional_values_are_not_used_as_values() {
    assert_main(
        r##"import "vendor:claude"
coder :: agent(claude) {
  model "opus"
}

uses :: proc(s: string?, flag: bool?, n: int?, xs: list[string]?, prompt: string?) {
  $ echo #{s}
  if flag {
    $ echo yes
  }
  m := n + 1
  o := n < 3
  p := xs[0]
  for x in xs {
    $ echo #{x}
  }
  q := len(xs)
  r := coder <- prompt
  t := -n
}
"##,
        r##"daemon.afkd:7:12: error: cannot interpolate a string?
  $ echo #{s}
           ^
  hint: s may be nil: #{s ?? "…"}, or check it first: if s != nil { … }
daemon.afkd:8:6: error: a condition is a bool, found bool?
  if flag {
     ^^^^
  hint: flag may be nil: give a fallback, flag ?? false
daemon.afkd:11:8: error: cannot apply + to int? and int
  m := n + 1
       ^^^^^
  hint: n may be nil: check it first with if n != nil { … }, or give a fallback: n ?? …
daemon.afkd:12:8: error: cannot order int?
  o := n < 3
       ^^^^^
  hint: n may be nil: check it first with if n != nil { … }, or give a fallback: n ?? …
daemon.afkd:13:8: error: cannot index a list[string]?, which may be nil
  p := xs[0]
       ^^
  hint: xs may be nil: check it first with if xs != nil { … }, or give a fallback: xs ?? …
daemon.afkd:14:12: error: cannot iterate a list[string]?, which may be nil
  for x in xs {
           ^^
  hint: xs may be nil: check it first with if xs != nil { … }, or give a fallback: xs ?? …
daemon.afkd:17:12: error: expected a list, map or string, found list[string]?
  q := len(xs)
           ^^
  hint: xs may be nil: check it first with if xs != nil { … }, or give a fallback: xs ?? …
daemon.afkd:18:17: error: expected string, found string?
  r := coder <- prompt
                ^^^^^^
  note: "prompt" is a string?, declared here (daemon.afkd:6)
  hint: prompt may be nil: check it first with if prompt != nil { … }, or give a fallback: prompt ?? …
daemon.afkd:19:8: error: cannot apply - to int?
  t := -n
       ^^
  hint: n may be nil: check it first with if n != nil { … }, or give a fallback: n ?? …
"##,
    );
}

#[test]
fn constant_reads_stay_plain() {
    // A literal key path off a constant or a template binding is a plain `V`, its keys
    // checked at load by the IR builder (`ir.rs`); a computed key, a parenthesized root
    // and a map literal are read at run time, so they are `V?`.
    assert_main(
        r##"
SITES :: { blog: { dir: "/srv/日本 blog" }, "web-ui": { dir: "/srv/ui" } }
KEY :: "blog"

for site, cfg in SITES {
  DIRS[site] :: cfg.dir
}

need :: proc(s: string) {
  $ echo #{s}
}

reads :: proc(name: string) {
  need(SITES.blog.dir)
  need(SITES["web-ui"].dir)
  need(DIRS.blog)
  need(SITES[name].dir)
  need(SITES[KEY].dir)
  need((SITES).blog.dir)
  need({ a: "1" }.a)
}
"##,
        r##"daemon.afkd:17:8: error: cannot read .dir of a map[string]?, which may be nil
  need(SITES[name].dir)
       ^^^^^^^^^^^^^^^
  hint: copy it into a local and check that: x := SITES[name], then if x != nil { … }
daemon.afkd:18:8: error: cannot read .dir of a map[string]?, which may be nil
  need(SITES[KEY].dir)
       ^^^^^^^^^^^^^^
  hint: copy it into a local and check that: x := SITES[KEY], then if x != nil { … }
daemon.afkd:19:8: error: cannot read .dir of a map[string]?, which may be nil
  need((SITES).blog.dir)
       ^^^^^^^^^^^^^^^^
  hint: copy it into a local and check that: x := (SITES).blog, then if x != nil { … }
daemon.afkd:20:8: error: expected string, found string?
  need({ a: "1" }.a)
       ^^^^^^^^^^^^
  note: parameter s of need is declared here (daemon.afkd:9)
  hint: { a: "1" }.a may be nil: give a fallback with { a: "1" }.a ?? …, or copy it into a local and check that: x := { a: "1" }.a, then if x != nil { … }
"##,
    );
}

#[test]
fn a_templated_name_read_is_never_nil() {
    // `DIRS[name]` picks an expansion at run time and fails the run when none has the
    // key (the engine's `a_templated_name_picked_at_run_time_is_never_nil`), so it is the
    // plain item, never a `V?`: it fits a `string`, and a nil check or `??` on it is
    // refused.
    assert_main(
        r##"
SITES :: { blog: { dir: "/srv/日本 blog" }, "web-ui": { dir: "/srv/ui" } }

for site, cfg in SITES {
  DIRS[site] :: cfg.dir
}

need :: proc(s: string) {
  $ echo #{s}
}

reads :: proc(name: string) {
  need(DIRS[name])
  dir := DIRS[name]
  if dir == nil {
    return
  }
  need(DIRS[name] ?? "/srv/ウェブ")
}
"##,
        r##"daemon.afkd:15:6: error: dir is a string, which is never nil
  if dir == nil {
     ^^^^^^^^^^
  hint: only a T? may be nil, and a string always holds a value: drop the comparison
daemon.afkd:18:8: error: the left side of ?? is never nil
  need(DIRS[name] ?? "/srv/ウェブ")
       ^^^^^^^^^^
  hint: ?? gives a fallback for a T? value (env[name], a map read m[k], a T? local or call), or an unset env.NAME
"##,
    );
}

#[test]
fn optional_types_are_refused_where_their_type_is() {
    assert_main(
        r##"import "core"; import "core:fs"
bad :: proc(r: fs.Error?) -> core.Scope? {
  return nil
}
"##,
        r##"daemon.afkd:2:30: error: core.Scope cannot be a parameter or return type
bad :: proc(r: fs.Error?) -> core.Scope? {
                             ^^^^^^^^^^
  hint: a core.Scope is valid only directly after with: call the withable there, as in with git.worktree(rev) { … }
"##,
    );
}
