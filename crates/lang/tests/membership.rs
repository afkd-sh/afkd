//! Membership (lang-v2 §6.3, §6.7): `has_key(m, key)` tests a map's keys and
//! `contains(xs, x)` a list's items, as prelude calls; `in` is no operator, so `k in m`,
//! `x in xs` and `!(x in xs)` are load errors whose hint writes the call with the
//! operands as written. Each load error is a golden of the full §18.1 text a user reads.

mod support;

use afkd_lang::format;
use support::{assert_typecheck, config_dir};

/// Both calls over every kind of map and list a program holds, `.member` taking the
/// list's enum, an empty `[ ]` its item type from the item, and `!` negating either
/// without parentheses, in conditions, assignments and arguments.
const CALLS: &str = r##"// Where a build ships.
Target :: enum { staging, production }

Site :: struct { name: string, owners: map[string] }

TARGETS :: [ Target.staging ]
OWNERS  :: { blog: "ada", "web-ui": "グレース", "日本": "花子" }

report :: proc(found: bool) {
  $ echo found=#{found}
}

ship :: proc(t: Target, m: map[int], site: Site, names: list[string]) {
  counts := { staging: 1, production: 2 }
  if has_key(counts, t) {
    $ echo #{counts[t] ?? 0}
  }
  if !contains(TARGETS, t) && contains(TARGETS, .staging) {
    $ echo not listed
  }
  found := has_key(m, "日本") || has_key(site.owners, site.name) || !has_key(OWNERS, "web-ui")
  found = found && has_key({ "naïve — 素朴": 1 }, site.name)
  report(contains(names, "naïve — 素朴") || !contains([ ], t))
  report(contains([ 1, 2, 3 ], len(names)) && !contains([ Target.production, .staging ], t))
  delete_key(counts, t)
  if !has_key(counts, t) || contains([ Target.production ], .production) {
    $ echo #{found}
  }
}
"##;

#[test]
fn has_key_and_contains_check_clean_and_format_as_written() {
    let dir = config_dir(&[("daemon.afkd", CALLS)]);
    assert_typecheck(dir.path(), &[], &[], "");
    assert_eq!(format(CALLS).as_deref(), Ok(CALLS));
}

#[test]
fn contains_and_has_key_refuse_what_in_refused() {
    // An item of another type, a value that is not a list or map, a key that is
    // neither a string nor an enum value, and a `.member` the list's enum lacks.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"
Target :: enum { staging, production }

TARGETS :: [ Target.staging ]

go :: proc(name: string, xs: list[string], m: map[int], maybe: list[string]?) {
  a := contains([ "a", "日本" ], 3)
  b := contains("abc", name)
  c := has_key(xs, "a")
  d := has_key(m, 3)
  e := contains(TARGETS, .stagng)
  f := contains(maybe, name)
  g := contains([ sh("true") ], sh("false"))
}
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:7:8: error: cannot compare int with string
  a := contains([ "a", "日本" ], 3)
       ^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: the second argument of contains is one item of the list
daemon.afkd:8:17: error: expected a list, found string
  b := contains("abc", name)
                ^^^^^
daemon.afkd:9:16: error: expected a map, found list[string]
  c := has_key(xs, "a")
               ^^
daemon.afkd:10:19: error: expected string, found int
  d := has_key(m, 3)
                  ^
  hint: write "3"
daemon.afkd:11:27: error: Target has no member "stagng"
  e := contains(TARGETS, .stagng)
                          ^^^^^^
  hint: did you mean .staging?
daemon.afkd:12:17: error: expected a list, found list[string]?
  f := contains(maybe, name)
                ^^^^^
  hint: maybe may be nil: check it first with if maybe != nil { … }, or give a fallback: maybe ?? …
daemon.afkd:13:8: error: core.Process_Result values cannot be compared
  g := contains([ sh("true") ], sh("false"))
       ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: compare their fields one by one
"##,
    );
}

#[test]
fn in_is_not_an_operator() {
    // One error per `in`, whatever its operands, whose hint is the call written with
    // their text; `!(x in xs)` is one error over the whole negation.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"
Target :: enum { staging, production }

TARGETS :: [ Target.staging ]
OWNERS  :: { blog: "ada", "web-ui": "グレース" }
LISTED  :: "blog" in OWNERS

Site :: struct { name: string, owners: map[string] }

ship :: proc(t: Target, xs: list[string], x: string, site: Site) {
  counts := { staging: 1, production: 2 }
  if t in counts {
    $ echo #{counts[t] ?? 0}
  }
  if !(x in xs) {
    $ echo missing
  }
  a := !(x in OWNERS) && .staging in TARGETS
  b := "日本" in [ "a", "日本" ]
  c := x in [ ]
  d := x in "abc"
  e := site.name in site.ownrs
}
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:6:12: error: in is not an operator; test membership with a call
LISTED  :: "blog" in OWNERS
           ^^^^^^^^^^^^^^^^
  hint: write has_key(OWNERS, "blog")
daemon.afkd:12:6: error: in is not an operator; test membership with a call
  if t in counts {
     ^^^^^^^^^^^
  hint: write has_key(counts, t)
daemon.afkd:15:6: error: in is not an operator; test membership with a call
  if !(x in xs) {
     ^^^^^^^^^^
  hint: write !contains(xs, x)
daemon.afkd:18:8: error: in is not an operator; test membership with a call
  a := !(x in OWNERS) && .staging in TARGETS
       ^^^^^^^^^^^^^^
  hint: write !has_key(OWNERS, x)
daemon.afkd:18:26: error: in is not an operator; test membership with a call
  a := !(x in OWNERS) && .staging in TARGETS
                         ^^^^^^^^^^^^^^^^^^^
  hint: write contains(TARGETS, .staging)
daemon.afkd:19:8: error: in is not an operator; test membership with a call
  b := "日本" in [ "a", "日本" ]
       ^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: write contains([ "a", "日本" ], "日本")
daemon.afkd:20:8: error: in is not an operator; test membership with a call
  c := x in [ ]
       ^^^^^^^^
  hint: write contains([ ], x)
daemon.afkd:21:8: error: in is not an operator; test membership with a call
  d := x in "abc"
       ^^^^^^^^^^
  hint: write has_key("abc", x) over a map, or contains("abc", x) over a list
daemon.afkd:22:8: error: in is not an operator; test membership with a call
  e := site.name in site.ownrs
       ^^^^^^^^^^^^^^^^^^^^^^^
  hint: write has_key(site.ownrs, site.name) over a map, or contains(site.ownrs, site.name) over a list
daemon.afkd:22:26: error: Site has no field "ownrs"
  e := site.name in site.ownrs
                         ^^^^^
  hint: did you mean "owners"?
"##,
    );
}

#[test]
fn an_unknown_name_in_an_in_still_reports() {
    // The unknown name is still reported, beside the `in`'s one error.
    let dir = config_dir(&[(
        "daemon.afkd",
        "\ngo :: proc(x: string) {\n  e := x in nope.field\n}\n",
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:3:13: error: unknown name "nope"
  e := x in nope.field
            ^^^^
daemon.afkd:3:8: error: in is not an operator; test membership with a call
  e := x in nope.field
       ^^^^^^^^^^^^^^^
  hint: write has_key(nope.field, x) over a map, or contains(nope.field, x) over a list
"##,
    );
}

#[test]
fn membership_in_a_constant_is_not_load_time() {
    // Being calls, neither is evaluated at load, as `len` in a constant is not.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"
SITES  :: { blog: 1, "web-ui": 2 }
HAS    :: has_key(SITES, "blog")
LISTED :: contains([ "blog" ], "blog")
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:3:11: error: a constant must be known at load: a call is not
HAS    :: has_key(SITES, "blog")
          ^^^^^^^^^^^^^^^^^^^^^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
daemon.afkd:4:11: error: a constant must be known at load: a call is not
LISTED :: contains([ "blog" ], "blog")
          ^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
"##,
    );
}
