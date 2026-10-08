//! Multiple return values, `_` discards and `fail(…)` through the type checker
//! (lang-v2 §2.4, §7.2, §7.3, §7.6, §7.9, §7.10): `-> (A, B)`, `return a, b`, the
//! destructurings `a, b := f()` and `a, b = f()`, `_ = expr`, and `fail(…)` ending a
//! path. Each load error is the full §18.1 text a user reads, the parser's and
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
  head, m.k = split(line)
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
  $ echo #{head} #{tail} #{head2} #{tail2} #{m.k ?? ""} #{xs[1]} #{p.tail}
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
daemon.afkd:24:3: error: the 2 values that split returns are discarded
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
  builder <- prompt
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
daemon.afkd:24:3: error: the 2 values that fs.read_file returns are discarded
  fs.read_file(p)
  ^^^^^^^^^^^^^^^
  hint: use them: text, err := fs.read_file(…), or drop them with _ = fs.read_file(…)
daemon.afkd:26:8: error: fs.read_file returns 2 values, where one value is expected
  x := fs.read_file(p)
       ^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: text, err := fs.read_file(…)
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
fn fail_has_no_value() {
    assert_main(
        r#"
go :: proc(reason: string) {
  x := fail()
  $ echo #{fail(reason)}
  if fail() { }
  y := [ fail("a"), "b" ]
}
"#,
        r#"daemon.afkd:3:8: error: fail returns nothing, so it is a statement only
  x := fail()
       ^^^^^^
  hint: call it on a line of its own
daemon.afkd:4:12: error: fail returns nothing, so it is a statement only
  $ echo #{fail(reason)}
           ^^^^^^^^^^^^
  hint: call it on a line of its own
daemon.afkd:5:6: error: fail returns nothing, so it is a statement only
  if fail() { }
     ^^^^^^
  hint: call it on a line of its own
daemon.afkd:6:10: error: fail returns nothing, so it is a statement only
  y := [ fail("a"), "b" ]
         ^^^^^^^^^
  hint: call it on a line of its own
"#,
    );
}
