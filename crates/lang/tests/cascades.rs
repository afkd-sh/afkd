//! One mistake prints one error (lang-v2 §18.1): a value that already failed is not
//! reported again, a constant or local of the wrong type is reported at its first use
//! only (per expected type), and a misspelt field, setting or argument is not also
//! reported missing. Each golden is the whole rendered output, so both the count and the
//! wording are pinned.

mod support;

use support::{assert_typecheck, config_dir, provider};

const MAIN: (&str, &str) = ("daemon.afkd", "import \"apps\"\n");

#[test]
fn a_constant_of_the_wrong_type_used_three_times_is_one_error() {
    // Two lanes and a call all want an int; the constant is a string.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/lanes.afkd",
            r#"import "core:daemon"
LIMIT :: "3"

heavy :: queue {
  capacity LIMIT
}

light :: queue {
  capacity LIMIT
}

widen :: proc() {
  daemon.set_capacity(heavy, LIMIT)
}
"#,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/lanes.afkd:5:12: error: expected int, found string
  capacity LIMIT
           ^^^^^
  note: setting "capacity" takes an int
  note: "LIMIT" is a string, declared here (apps/lanes.afkd:2)
apps/lanes.afkd:13:3: warning: the daemon.Error? that daemon.set_capacity returns is never used
  daemon.set_capacity(heavy, LIMIT)
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.set_capacity(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.set_capacity(…)
"#,
    );
}

#[test]
fn a_local_that_already_failed_is_not_reported_again() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/label.afkd",
            r#"
greet :: proc(name: string) {
  $ echo #{name}
}

go :: proc(n: int) {
  label := n + "日本 ✓"
  $ echo #{label}
  greet(label)
  if label == "x" {
    $ echo same
  }
}
"#,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"apps/label.afkd:7:12: error: cannot apply + to int and string
  label := n + "日本 ✓"
           ^^^^^^^^^^^^
  hint: write "#{n}日本 ✓"
"##,
    );
}

#[test]
fn a_constant_that_already_failed_is_not_reported_again() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/consts.afkd",
            r##"
BASE :: 1 + "a"
FIRST :: BASE
SECOND :: [ BASE, BASE ]
THIRD :: "#{BASE}/リポ"
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/consts.afkd:2:9: error: cannot apply + to int and string
BASE :: 1 + "a"
        ^^^^^^^
  hint: write "1a"
"#,
    );
}

#[test]
fn a_misspelt_field_is_not_also_missing() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/repos.afkd",
            r#"
Repo :: struct { url: string, branch: string }

MAIN_REPO :: Repo{ url: "/srv/リポ", brnch: "main" }
"#,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/repos.afkd:4:36: error: Repo has no field "brnch"
MAIN_REPO :: Repo{ url: "/srv/リポ", brnch: "main" }
                                     ^^^^^
  hint: did you mean "branch"?
"#,
    );
}

#[test]
fn a_misspelt_setting_is_not_also_missing() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/nightly.afkd",
            r#"import "core"; import "core:schedule"
nightly :: service(daily) {
  att [ "03:00" ]
  on_run(run: core.Run) {
    $ make
  }
}
"#,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/nightly.afkd:3:3: error: unknown setting "att" for service(daily)
  att [ "03:00" ]
  ^^^
  hint: did you mean "at"?
"#,
    );
}

#[test]
fn a_misspelt_argument_is_not_also_missing() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/greet.afkd",
            r#"
greet :: proc(name: string) {
  $ echo #{name}
}

go :: proc() {
  greet(nme="世界")
}
"#,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/greet.afkd:7:9: error: greet has no parameter "nme"
  greet(nme="世界")
        ^^^
  hint: did you mean "name"?
"#,
    );
}

#[test]
fn a_positional_argument_passed_by_name_still_binds_its_place() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/copy.afkd",
            r#"
copy :: proc(src: string, dest: string) {
  $ cp #{src} #{dest}
}

go :: proc() {
  copy(src="/srv/日本", "/tmp/x")
}
"#,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/copy.afkd:7:8: error: src is positional
  copy(src="/srv/日本", "/tmp/x")
       ^^^
  hint: pass it without the name: "/srv/日本"
"#,
    );
}

#[test]
fn an_unknown_return_type_is_the_resolvers_alone() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/label.afkd",
            r#"
label :: proc(ok: bool) -> Strng {
  if ok {
    return
  }
  $ echo fell through
}
"#,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/label.afkd:2:28: error: unknown type "Strng"
label :: proc(ok: bool) -> Strng {
                           ^^^^^
  hint: did you mean "string"?
"#,
    );
}

#[test]
fn a_plugin_member_typo_is_one_error() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r#"
import "@test/kanban"

go :: proc(card: kanban.Card) {
  r := kanban.coment(card, "landed ✓")
  if r != nil {
    $ echo #{r.message}
  }
}
"#,
    )]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r#"daemon.afkd:5:15: error: plugin kanban has no action "coment"
  r := kanban.coment(card, "landed ✓")
              ^^^^^^
  hint: did you mean "comment"?
"#,
    );
}

#[test]
fn separate_mistakes_are_each_reported_in_file_order() {
    // A name far from every parameter may be a second mistake, so the missing argument
    // is reported too; and a constant used where another type is wanted is reported
    // once per type.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/a.afkd",
            r#"import "core:daemon"; import "core:time"
LIMIT :: "3"

greet :: proc(name: string) {
  $ echo #{name}
}

go :: proc() {
  greet(xyz="x")
  daemon.set_capacity(heavy, LIMIT)
  time.sleep(LIMIT)
}
"#,
        ),
        (
            "apps/b.afkd",
            r#"
heavy :: queue {
  capacity LIMIT
}

STAMP :: LIMIT + 1
"#,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"apps/a.afkd:9:3: error: missing argument name of greet
  greet(xyz="x")
  ^^^^^^^^^^^^^^
  note: greet is declared here (apps/a.afkd:4)
apps/a.afkd:9:9: error: greet has no parameter "xyz"
  greet(xyz="x")
        ^^^
  hint: its parameters are name
apps/a.afkd:10:3: warning: the daemon.Error? that daemon.set_capacity returns is never used
  daemon.set_capacity(heavy, LIMIT)
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.set_capacity(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.set_capacity(…)
apps/a.afkd:10:30: error: expected int, found string
  daemon.set_capacity(heavy, LIMIT)
                             ^^^^^
  note: parameter capacity of daemon.set_capacity takes an int
  note: "LIMIT" is a string, declared here (apps/a.afkd:2)
apps/a.afkd:11:14: error: expected duration, found string
  time.sleep(LIMIT)
             ^^^^^
  note: parameter d of time.sleep takes a duration
  note: "LIMIT" is a string, declared here (apps/a.afkd:2)
apps/b.afkd:6:10: error: cannot apply + to string and int
STAMP :: LIMIT + 1
         ^^^^^^^^^
  hint: write "#{LIMIT}1"
"##,
    );
}

#[test]
fn an_unterminated_string_on_either_side_of_plus_is_only_the_lexer_error() {
    // The checker still sees the literal, but with no closing quote it already failed:
    // a multibyte tail, a lone quote or an escaped last quote must not panic or add a
    // type error.
    let hint = "  hint: a \"...\" string ends on its own line; use a backtick string for multi-line text\n";
    for (source, expected) in [
        (
            "X :: 1 + \"日本\n",
            "apps/x.afkd:1:10: error: unterminated string\nX :: 1 + \"日本\n         ^^^^^\n",
        ),
        (
            "X :: 1 + \"\n",
            "apps/x.afkd:1:10: error: unterminated string\nX :: 1 + \"\n         ^\n",
        ),
        (
            "go :: proc(n: int) {\n  y := n + \"日本\n}\n",
            "apps/x.afkd:2:12: error: unterminated string\n  y := n + \"日本\n           ^^^^^\n",
        ),
        (
            "go :: proc(n: int) {\n  y := n + \"ab\\\"\n}\n",
            "apps/x.afkd:2:12: error: unterminated string\n  y := n + \"ab\\\"\n           ^^^^^\n",
        ),
    ] {
        let dir = config_dir(&[MAIN, ("apps/x.afkd", source)]);
        assert_typecheck(dir.path(), &[], &[], &format!("{expected}{hint}"));
    }
}
