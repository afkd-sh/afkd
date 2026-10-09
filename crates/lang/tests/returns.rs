//! Multiple return values, `_` discards and `fail(…)` through the type checker
//! (lang-v2 §2.4, §7.2, §7.3, §7.6, §7.9, §7.10): `-> (A, B)`, `return a, b`, the
//! destructurings `a, b := f()` and `a, b = f()`, `_ = expr`, `fail(…)` ending a path
//! and standing for a value of any type, and the §18.3 warning for code after a path
//! ends. Each load error is the full §18.1 text a user reads, the parser's and
//! resolver's diagnostics first.

mod support;

use support::{assert_typecheck, config_dir};

/// A two-value proc every fixture below calls, its second value unicode with a space.
const SPLIT: &str = r#"
split :: proc(s: string) -> (string, string) {
  return s, "日本 x"
}
"#;

/// Asserts that the entry file, `src` with [`SPLIT`] appended, type-checks to exactly
/// `expected`.
#[track_caller]
fn assert_main(src: &str, expected: &str) {
    let src = format!("{src}{SPLIT}");
    let dir = config_dir(&[("daemon.afkd", &src)]);
    assert_typecheck(dir.path(), &[], &[], expected);
}

#[test]
fn the_cards_example_checks_clean() {
    assert_main(
        r#"
Pair :: struct { head: string, tail: string }

go :: proc(line: string) -> (int, list[string]) {
  head, tail := split(line)
  head2, _ := split(line)
  _, tail2 := (split(line))
  m := { k: "" }
  xs := [ "", "" ]
  p := Pair{ head: "", tail: "" }
  head, m["k"] = split(line)
  xs[1], _ = split(line)
  p.tail, head2 = split(line)
  _ = sh("cargo fmt --check")
  _ = split(line)
  _ = len(xs)
  for c in [ "a", "it's" ] {
    if c == tail {
      return 1, [ c, head ]
    }
  }
  $ echo #{head} #{tail} #{head2} #{tail2} #{m["k"] ?? ""} #{xs[1]} #{p.tail}
  return len(head), [ tail ]
}
"#,
        "",
    );
}

#[test]
fn every_return_gives_one_value_per_return_type() {
    assert_main(
        r#"
too_few :: proc() -> (string, int) {
  return "a"
}

too_many :: proc() -> (string, int) {
  return "a", 1, true
}

bare :: proc(ok: bool) -> (string, int) {
  if ok {
    return
  }
  return "it's", 2
}

spread :: proc() -> (string, string) {
  return split("a b")
}

none :: proc() {
  return "a", "b"
}

typed :: proc() -> (string, int) {
  return 1, "名前"
}
"#,
        r#"daemon.afkd:3:10: error: return gives 1 value, but proc "too_few" returns 2
  return "a"
         ^^^
  hint: give one value per return type, comma-separated: (string, int)
daemon.afkd:7:10: error: return gives 3 values, but proc "too_many" returns 2
  return "a", 1, true
         ^^^^^^^^^^^^
  hint: give one value per return type, comma-separated: (string, int)
daemon.afkd:12:5: error: return needs 2 values: (string, int)
    return
    ^^^^^^
  hint: return them comma-separated: return …, …
daemon.afkd:18:10: error: return gives 1 value, but proc "spread" returns 2
  return split("a b")
         ^^^^^^^^^^^^
  hint: give one value per return type, comma-separated: (string, string)
daemon.afkd:22:10: error: proc "none" declares no return type, so return takes no value
  return "a", "b"
         ^^^^^^^^
  hint: declare them with -> (A, B) after the parameters
daemon.afkd:26:10: error: expected string, found int
  return 1, "名前"
         ^
  note: typed returns string (daemon.afkd:25)
  hint: write "1"
daemon.afkd:26:13: error: expected int, found string
  return 1, "名前"
            ^^^^^^
  note: typed returns int (daemon.afkd:25)
"#,
    );
}

#[test]
fn a_destructuring_names_one_value_each() {
    assert_main(
        r#"
one :: proc() -> int {
  return 1
}

go :: proc(x: string) {
  a, b, c := split(x)
  d, e := 3
  n := 0
  s := ""
  s, n = one()
  s, n = split(x)
  p, q = split(x)
  t, t := split(x)
  $ echo #{a} #{b} #{c} #{d} #{e} #{n} #{s} #{p} #{q} #{t}
}
"#,
        r#"daemon.afkd:13:3: error: "p" is not declared
  p, q = split(x)
  ^
  hint: declare it with `:=`: write `p, q := split(x)`
daemon.afkd:13:6: error: "q" is not declared
  p, q = split(x)
     ^
  hint: declare it with `:=`: write `p, q := split(x)`
daemon.afkd:14:6: error: "t" is already declared in this block
  t, t := split(x)
     ^
  note: the first is here (daemon.afkd:14)
  hint: use `=` to reassign
daemon.afkd:7:14: error: 3 names, but split(x) gives 2 values
  a, b, c := split(x)
             ^^^^^^^^
  hint: give one name per value; _ drops one
daemon.afkd:8:11: error: 2 names, but 3 gives 1 value
  d, e := 3
          ^
  hint: give one name per value; _ drops one
daemon.afkd:11:10: error: 2 names, but one() gives 1 value
  s, n = one()
         ^^^^^
  hint: give one name per value; _ drops one
daemon.afkd:12:10: error: expected int, found string
  s, n = split(x)
         ^^^^^^^^
  note: n is declared here (daemon.afkd:9)
"#,
    );
}

#[test]
fn a_multi_value_call_stands_only_where_several_values_may() {
    assert_main(
        r#"import "vendor:claude"
critic :: agent(claude)

Pair :: struct { head: string }

take :: proc(s: string) -> string {
  return s
}

shout :: proc(s: string) -> string {
  return split(s)
}

go :: proc(x: string) {
  y := take(split(x))
  m := split(x) + "!"
  $ echo #{split(x)}
  if split(x) {
  }
  r := critic <- split(x)
  xs := [ split(x) ]
  p := Pair{ head: split(x) }
  z := split(x)
  split(x)
  $ echo #{y} #{m} #{r.text} #{xs[0]} #{p.head} #{z}
}
"#,
        r#"daemon.afkd:11:10: error: split returns 2 values, where one value is expected
  return split(s)
         ^^^^^^^^
  hint: destructure them first, one name per value: a, b := split(…)
daemon.afkd:15:13: error: split returns 2 values, where one value is expected
  y := take(split(x))
            ^^^^^^^^
  hint: destructure them first, one name per value: a, b := split(…)
daemon.afkd:16:8: error: split returns 2 values, where one value is expected
  m := split(x) + "!"
       ^^^^^^^^
  hint: destructure them first, one name per value: a, b := split(…)
daemon.afkd:17:12: error: split returns 2 values, where one value is expected
  $ echo #{split(x)}
           ^^^^^^^^
  hint: destructure them first, one name per value: a, b := split(…)
daemon.afkd:18:6: error: split returns 2 values, where one value is expected
  if split(x) {
     ^^^^^^^^
  hint: destructure them first, one name per value: a, b := split(…)
daemon.afkd:20:18: error: split returns 2 values, where one value is expected
  r := critic <- split(x)
                 ^^^^^^^^
  hint: destructure them first, one name per value: a, b := split(…)
daemon.afkd:21:11: error: split returns 2 values, where one value is expected
  xs := [ split(x) ]
          ^^^^^^^^
  hint: destructure them first, one name per value: a, b := split(…)
daemon.afkd:22:20: error: split returns 2 values, where one value is expected
  p := Pair{ head: split(x) }
                   ^^^^^^^^
  hint: destructure them first, one name per value: a, b := split(…)
daemon.afkd:23:8: error: split returns 2 values, where one value is expected
  z := split(x)
       ^^^^^^^^
  hint: destructure them first, one name per value: a, b := split(…)
daemon.afkd:24:3: warning: the 2 values that split returns are never used
  split(x)
  ^^^^^^^^
  hint: use them: a, b := split(…), or drop them with _ = split(…)
"#,
    );
}

#[test]
fn the_discard_is_never_read_or_declared() {
    assert_main(
        r#"
go :: proc() {
  x := _
  _ += 1
  _.k = "v"
  $ echo #{_}
  _ := 3
  _, _ := split("a")
  _, _ = split("a")
  $ echo #{x}
}
"#,
        r#"daemon.afkd:8:3: error: a destructuring of only _ keeps nothing
  _, _ := split("a")
  ^^^^
  hint: drop every value with `_ = …`
daemon.afkd:9:3: error: a destructuring of only _ keeps nothing
  _, _ = split("a")
  ^^^^
  hint: drop every value with `_ = …`
daemon.afkd:3:8: error: "_" cannot be read
  x := _
       ^
  hint: give the value a name to read it
daemon.afkd:4:3: error: "_" cannot be read
  _ += 1
  ^
  hint: give the value a name to read it
daemon.afkd:5:3: error: "_" cannot be read
  _.k = "v"
  ^
  hint: give the value a name to read it
daemon.afkd:6:12: error: "_" cannot be read
  $ echo #{_}
           ^
  hint: give the value a name to read it
daemon.afkd:7:3: error: "_" discards a value and declares nothing
  _ := 3
  ^
  hint: drop the value with `_ = …`, or give it a name
"#,
    );
}

#[test]
fn a_result_type_may_be_among_the_return_types() {
    assert_main(
        r#"import "core"; import "core:fs"
fetch :: proc() -> (int, fs.Error?) {
  return 1, fs.make_dir("/srv/キャッシュ")
}

fetched :: proc() -> bool {
  n, r := fetch()
  return n > 0 && r == nil
}

scoped :: proc() -> (int, core.Scope) {
  fail("never")
}
"#,
        r#"daemon.afkd:11:27: error: core.Scope cannot be a parameter or return type
scoped :: proc() -> (int, core.Scope) {
                          ^^^^^^^^^^
  hint: a core.Scope is valid only directly after with: call the withable there, as in with git.worktree(rev) { … }
"#,
    );
}

#[test]
fn a_parallel_branch_cannot_destructure_into_an_outer_local() {
    assert_main(
        r#"
go :: proc(x: string) {
  a := ""
  parallel {
    a, _ = split(x)
    {
      b, c := split(x)
      $ echo #{b} #{c}
    }
  }
  $ echo #{a}
}
"#,
        r#"daemon.afkd:5:5: error: a parallel branch cannot assign a, declared outside it
    a, _ = split(x)
    ^
  note: a is declared here (daemon.afkd:3)
  hint: declare a local in the branch with :=, or assign after the parallel
"#,
    );
}

#[test]
fn fs_read_file_gives_its_error_destructured() {
    assert_main(
        r##"import "core:fs"; import "vendor:claude"
NOTES :: "/srv/notes ünï"

builder :: agent(claude)

go :: proc(p: string) {
  notes, err := fs.read_file("#{NOTES}/40 commit ✓.md")
  if err != nil {
    notes = "no notes"
    $ echo "#{err.message} — #{err.path}"
  }
  prompt, _ := fs.read_file("#{NOTES}/prompt.md")
  _ = builder <- prompt
  text, _ := (fs.read_file(p))
  a, e := fs.read_file(p)
  a, e = fs.read_file("#{NOTES}/日本.md")
  _ = fs.read_file(p)
  if e != nil {
    $ echo #{e.message}
  }
  $ echo #{notes} #{text} #{a} #{e == nil}
}
"##,
        "",
    );
}

#[test]
fn fs_read_file_errors_are_the_usual_ones() {
    // `fs.read_file` has no one-value form (§7.9): a `:=`, a send, an argument, an
    // interpolation and a one-value `return` are each the multi-value error every call
    // gets, and a bare statement the multi-value statement error.
    assert_main(
        r##"import "core:fs"; import "vendor:claude"
NOTES :: "/srv/notes ünï"

builder :: agent(claude)

both :: proc(p: string) -> (string, fs.Error?) {
  return fs.read_file(p)
}

whole :: proc(p: string) -> string {
  return fs.read_file(p)
}

wc :: proc(text: string) -> int {
  return len(text)
}

go :: proc(p: string) {
  text, err := fs.read_file(p)
  $ echo #{text} #{err}
  a, b, c := fs.read_file(p)
  s := ""
  _, s = fs.read_file(p)
  fs.read_file(p)
  $ echo #{a} #{b} #{c} #{s}
  x := fs.read_file(p)
  builder <- fs.read_file("#{NOTES}/プロンプト ✓.md")
  n := wc(fs.read_file(p))
  $ echo #{fs.read_file(p)} #{x} #{n}
}
"##,
        r##"daemon.afkd:7:10: error: return gives 1 value, but proc "both" returns 2
  return fs.read_file(p)
         ^^^^^^^^^^^^^^^
  hint: give one value per return type, comma-separated: (string, fs.Error?)
daemon.afkd:11:10: error: fs.read_file returns 2 values, where one value is expected
  return fs.read_file(p)
         ^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: text, err := fs.read_file(…)
daemon.afkd:20:20: error: cannot interpolate an fs.Error?
  $ echo #{text} #{err}
                   ^^^
  hint: err is nil when the call worked: check it first, then read a field: if err != nil { … #{err.message} … }
daemon.afkd:21:14: error: 3 names, but fs.read_file(p) gives 2 values
  a, b, c := fs.read_file(p)
             ^^^^^^^^^^^^^^^
  hint: give one name per value; _ drops one
daemon.afkd:23:10: error: expected string, found fs.Error?
  _, s = fs.read_file(p)
         ^^^^^^^^^^^^^^^
  note: s is declared here (daemon.afkd:22)
daemon.afkd:24:3: warning: the 2 values that fs.read_file returns are never used
  fs.read_file(p)
  ^^^^^^^^^^^^^^^
  hint: use them: text, err := fs.read_file(…), or drop them with _ = fs.read_file(…)
daemon.afkd:26:8: error: fs.read_file returns 2 values, where one value is expected
  x := fs.read_file(p)
       ^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: text, err := fs.read_file(…)
daemon.afkd:27:3: warning: the claude.Reply that builder <- … returns is never used
  builder <- fs.read_file("#{NOTES}/プロンプト ✓.md")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := builder <- … then if !r.ok { fail(r.error) }, or drop it with _ = builder <- …
daemon.afkd:27:14: error: fs.read_file returns 2 values, where one value is expected
  builder <- fs.read_file("#{NOTES}/プロンプト ✓.md")
             ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: text, err := fs.read_file(…)
daemon.afkd:28:11: error: fs.read_file returns 2 values, where one value is expected
  n := wc(fs.read_file(p))
          ^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: text, err := fs.read_file(…)
daemon.afkd:29:12: error: fs.read_file returns 2 values, where one value is expected
  $ echo #{fs.read_file(p)} #{x} #{n}
           ^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: text, err := fs.read_file(…)
"##,
    );
}

#[test]
fn a_proc_ending_in_fail_needs_no_return() {
    // `fail(…)` never returns (lang-v2 §7.10): it ends a path for §7.6, and narrows the
    // rest of its block after `if x == nil { fail(…) }` as `return` does (§5.7).
    assert_main(
        r#"
NOTES :: { plan: "計画 ✓" }

last :: proc(reason: string) -> int {
  fail(reason)
}

pick :: proc(ok: bool) -> (int, string) {
  if ok {
    return 1, "日本 ✓"
  } else if !ok {
    fail()
  } else {
    fail("never — 決して")
  }
}

size :: proc(key: string) -> int {
  path := NOTES[key]
  if path == nil {
    fail("no path for #{key} — 日本")
  }
  return len(path)
}

wrapped :: proc() -> int {
  (fail("in parentheses"))
}
"#,
        "",
    );
}

#[test]
fn fail_stands_where_any_value_is_expected() {
    // `fail(…)` is `never` (lang-v2 §7.10): it fits every expected type, and where it
    // meets another type the result is that type, so `?? fail(…)` gives a plain `T`.
    assert_main(
        r##"
greet :: proc(name: string) { }
names :: proc(xs: list[string]) { }
count :: proc(m: map[string]) -> int {
  return fail("no count — 日本 ✓")
}

go :: proc(state: map[string], ok: bool, n: int) {
  branch := state["web-ui"] ?? fail("no branch for 日本 ✓")
  greet(branch)
  greet(fail())
  ys := [ fail("a"), "b" ]
  names(ys)
  names([ "x", fail("no second — 決して") ])
  m := { a: fail(), b: "x" }
  greet(m["a"] ?? "")
  if ok && fail() { }
  if ok || fail("short — ✓") { }
  if fail() { }
  if n == fail() { }
  if fail("first") < n { }
  total := n + fail()
  $ echo #{fail("in a command")} #{total}
  y: int = fail()
  z := 1
  z = fail()
  w := len(fail())
  $ echo "#{fail()} #{y} #{z} #{w}"
  if contains(ys, fail()) || has_key(state, fail()) { }
}
"##,
        "",
    );
}

#[test]
fn a_fail_fallback_leaves_a_plain_value() {
    // The `??` gives the left side's `T`, never a `T?`: a `string` is no `bool`, and
    // `len` takes it without a nil check.
    assert_main(
        r#"
go :: proc(state: map[string]) {
  flag: bool = state["web-ui"] ?? fail("missing")
  n := len(state["web-ui"] ?? fail())
}
"#,
        r##"daemon.afkd:3:16: error: expected bool, found string
  flag: bool = state["web-ui"] ?? fail("missing")
               ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  note: local flag is declared here (daemon.afkd:3)
"##,
    );
}

#[test]
fn fail_has_no_value_to_bind() {
    // Nothing gives `fail(…)` a type on the right of `:=`, a destructuring or `_ =`, so
    // it is an error, whose hint writes the call when it is the whole value; a call that
    // returns nothing keeps its own.
    assert_main(
        r#"
import "core:time"

go :: proc(m: map[string], reason: string) {
  x := fail()
  x2 := (fail("日本 — no value ✓"))
  a, b := fail()
  a2 := ""
  b2 := ""
  a2, b2 = fail(reason)
  _ = fail("r")
  n := -fail("negated — ✓")
  d := delete_key(m, "k")
  t := time.sleep(1s)
}
"#,
        r##"daemon.afkd:5:8: error: fail never returns, so it has no value to bind
  x := fail()
       ^^^^^^
  hint: call it on a line of its own: fail()
daemon.afkd:6:10: error: fail never returns, so it has no value to bind
  x2 := (fail("日本 — no value ✓"))
         ^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: call it on a line of its own: fail("日本 — no value ✓")
daemon.afkd:7:11: error: fail never returns, so it has no value to bind
  a, b := fail()
          ^^^^^^
  hint: call it on a line of its own: fail()
daemon.afkd:10:12: error: fail never returns, so it has no value to bind
  a2, b2 = fail(reason)
           ^^^^^^^^^^^^
  hint: call it on a line of its own: fail(reason)
daemon.afkd:11:7: error: fail never returns, so it has no value to bind
  _ = fail("r")
      ^^^^^^^^^
  hint: call it on a line of its own: fail("r")
daemon.afkd:12:8: error: fail never returns, so it has no value to bind
  n := -fail("negated — ✓")
       ^^^^^^^^^^^^^^^^^^^^
  hint: call fail(…) on a line of its own
daemon.afkd:13:8: error: delete_key returns nothing, so it is a statement only
  d := delete_key(m, "k")
       ^^^^^^^^^^^^^^^^^^
  hint: call it on a line of its own
daemon.afkd:14:8: error: time.sleep returns nothing, so it is a statement only
  t := time.sleep(1s)
       ^^^^^^^^^^^^^^
  hint: call it on a line of its own
"##,
    );
}

#[test]
fn only_a_fail_statement_ends_a_path() {
    // §7.6: a `fail(…)` inside an expression ends no path, and narrows nothing but the
    // local it gives a value to.
    assert_main(
        r#"
first :: proc(m: map[string]) -> int {
  y: int = fail()
}

second :: proc(x: string?) -> int {
  y := x ?? fail()
  n := len(y)
  return len(x)
}
"#,
        r##"daemon.afkd:4:1: error: proc "first" can reach its end without returning int
}
^
  hint: end every path with return or fail(…)
daemon.afkd:9:14: error: expected a list, map or string, found string?
  return len(x)
             ^
  hint: x may be nil: check it first with if x != nil { … }, or give a fallback: x ?? …
"##,
    );
}

#[test]
fn code_after_a_path_ends_warns_once_per_block() {
    // §18.3: one warning per block, on its first statement that never runs, with a note
    // at what ended every path. Validation still passes.
    assert_main(
        r##"
import "core"; import "core:git"; import "core:manual"

after_return :: proc() -> int {
  return 1
  $ echo "never — 日本"
  $ echo twice
}

after_fail :: proc(reason: string) {
  fail(reason)
  $ echo never
  return
}

after_parens :: proc() {
  (fail())
  $ echo never
}

after_if :: proc(ok: bool) -> int {
  if ok {
    return 1
  } else if !ok {
    fail("both — ✓")
  } else {
    return 2
  }
  $ echo never
}

after_with :: proc(rev: string) -> int {
  with git.worktree(rev) {
    return 1
  }
  $ echo never
}

after_block :: proc() {
  {
    fail()
  }
  $ echo never
}

in_a_loop :: proc(xs: list[string]) {
  for x in xs {
    break
    $ echo "#{x}"
  }
}

plain :: service(manual) {
  on_run(run: core.Run) {
    if run.id == "" {
      return
      $ echo never
    }
  }
}

fine :: proc(ok: bool, x: string?) -> int {
  if ok {
    return 1
  }
  y := x ?? fail()
  z: int = fail()
  parallel {
    fail("a")
    $ echo b
  }
  return len(y) + z
}
"##,
        r##"daemon.afkd:6:3: warning: code after return never runs
  $ echo "never — 日本"
  ^^^^^^^^^^^^^^^^^^^^^
  note: return ends the proc here (daemon.afkd:5)
daemon.afkd:12:3: warning: code after fail(…) never runs
  $ echo never
  ^^^^^^^^^^^^
  note: fail(…) ends the run here (daemon.afkd:11)
daemon.afkd:18:3: warning: code after fail(…) never runs
  $ echo never
  ^^^^^^^^^^^^
  note: fail(…) ends the run here (daemon.afkd:17)
daemon.afkd:29:3: warning: code after if/else never runs
  $ echo never
  ^^^^^^^^^^^^
  note: each branch of this if/else returns, breaks or fails (daemon.afkd:22)
daemon.afkd:36:3: warning: code after return never runs
  $ echo never
  ^^^^^^^^^^^^
  note: return ends the proc here (daemon.afkd:34)
daemon.afkd:43:3: warning: code after fail(…) never runs
  $ echo never
  ^^^^^^^^^^^^
  note: fail(…) ends the run here (daemon.afkd:41)
daemon.afkd:49:5: warning: code after break never runs
    $ echo "#{x}"
    ^^^^^^^^^^^^^
  note: break leaves the loop here (daemon.afkd:48)
daemon.afkd:57:7: warning: code after return never runs
      $ echo never
      ^^^^^^^^^^^^
  note: return ends the slot here (daemon.afkd:56)
"##,
    );
}

#[test]
fn never_is_no_type_a_program_writes() {
    // `never` is fail's alone: no proc declares it, no local is typed with it, and it is
    // not reserved.
    assert_main(
        r##"
p :: proc() -> never {
  fail()
}

go :: proc() {
  x: never = fail()
  never := 1
  $ echo #{never}
}
"##,
        r##"daemon.afkd:2:16: error: unknown type "never"
p :: proc() -> never {
               ^^^^^
  hint: the types are int, float, bool, string, duration, list[T], map[T], an enum or struct of this package or an imported one, and qualified types: a std package's types such as claude.Agent and fs.Error, and a plugin's handle types such as kanban.Card
daemon.afkd:7:6: error: unknown type "never"
  x: never = fail()
     ^^^^^
  hint: the types are int, float, bool, string, duration, list[T], map[T], an enum or struct of this package or an imported one, and qualified types: a std package's types such as claude.Agent and fs.Error, and a plugin's handle types such as kanban.Card
"##,
    );
}
