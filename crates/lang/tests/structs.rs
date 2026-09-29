//! User structs (lang-v2 §5.8, amendment §8): `Name :: struct { field: type, … }`,
//! literals `Name{ field: value }` with every field required and no defaults, value
//! semantics, `==` by fields, and no interpolation of a whole struct. Each load error is
//! a golden of the full §18.1 text a user reads.

mod support;

use afkd_lang::resolve;
use support::{
    assert_text, assert_typecheck, config_dir, env_of, load_dir, parse_diagnostics, tree, values,
    with_env,
};

/// The main file of a tree whose package `apps` holds the files under test.
const MAIN: (&str, &str) = ("daemon.afkd", "package main\nimport \"apps\"\n");

/// Package `shared`, which declares a struct another package names as `shared.Remote`.
const SHARED: (&str, &str) = (
    "shared/remote.afkd",
    "package shared\n\nRemote :: struct { name: string, url: string }\n",
);

/// The `Repo` struct of §5.8, which the fixtures below share.
const REPO: &str = r#"Repo :: struct {
  path:   string,
  branch: string,
  checks: list[string],
}
"#;

/// Asserts that package `apps`, made of `src` with [`REPO`] appended and `shared`
/// imported, type-checks to exactly `expected`.
#[track_caller]
fn assert_apps(src: &str, expected: &str) {
    let src = format!("package apps\nimport \"shared\"\n\n{src}\n{REPO}");
    let dir = config_dir(&[MAIN, ("apps/repos.afkd", &src), SHARED]);
    assert_typecheck(dir.path(), &[], &[], expected);
}

#[test]
fn a_struct_declaration_parses_and_checks() {
    let src = r#"package main

Repo :: struct {
  path:   string,
  branch: string,
  checks: list[string],
}

Job :: struct { repo: shared.Repo, tags: map[string], stage: "canary" | "stable" }
"#;
    assert_text(&parse_diagnostics(src), "");
    assert_text(
        &tree(src),
        r##"package main
Repo :: struct { path: string, branch: string, checks: list[string] }
Job :: struct { repo: shared.Repo, tags: map[string], stage: "canary" | "stable" }
"##,
    );

    // A struct is a type wherever a type is written: a parameter, a return, a list's
    // or map's item, another struct's field, and across packages.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/repos.afkd",
            r##"package apps
import "shared"

MASTER :: "master"

Repo :: struct {
  path:   string,
  branch: string,
  checks: list[string],
}

Fleet :: struct {
  primary: Repo,
  mirrors: list[Repo],
  by_host: map[Repo],
  remote:  shared.Remote,
  stage:   "canary" | "stable",
}

afkd_repo :: Repo{ path: "/srv/日本/afkd", branch: MASTER, checks: [ "cargo test", "cargo clippy -- -D warnings" ] }

prod_fleet :: Fleet{
  primary: afkd_repo,
  mirrors: [ afkd_repo, Repo{ path: "/srv/mirror", branch: "main", checks: [ ] } ],
  by_host: { "ci.example": afkd_repo },
  remote:  shared.Remote{ name: "origin", url: "https://git.example/afkd.git" },
  stage:   "canary",
}

nightly :: proc(repo: Repo, ~dry: bool = false) -> Repo {
  for check in repo.checks {
    if !dry {
      sh(check)
    }
  }
  copy := repo
  copy.branch = "nightly/#{repo.branch}"
  return copy
}

primary :: proc(f: Fleet) -> Repo {
  return f.primary
}

remotes :: proc() -> list[shared.Remote] {
  return [ prod_fleet.remote, shared.Remote{ name: "backup", url: "ssh://backup/afkd" } ]
}

site :: service(daily) {
  at [ "09:00" ]
  on_run(run) {
    built := nightly(primary(prod_fleet), dry=true)
    $ echo "#{built.path} #{built.branch} #{len(remotes())}"
  }
}
"##,
        ),
        SHARED,
    ]);
    assert_typecheck(dir.path(), &[], &[], "");

    // No fields, a field declared twice, the §2.6 comma rules, and a struct stamped
    // out by a template `for`.
    assert_apps(
        r#"Empty :: struct { }

Twice :: struct {
  path:   string,
  branch: string,
  path:   string,
}

One :: struct { x: int, }
Two :: struct {
  x: int,
  y: int
}

for name in [ "a", "b" ] {
  Tpl[name] :: struct { x: int }
}
"#,
        r##"apps/repos.afkd:4:10: error: a struct declares at least one field
Empty :: struct { }
         ^^^^^^^^^^
  hint: write its fields: `Name :: struct { field: type, … }`
apps/repos.afkd:12:23: error: trailing `,` in a one-line field list
One :: struct { x: int, }
                      ^
  hint: drop it; only a field list spanning lines ends in `,`
apps/repos.afkd:15:9: error: missing trailing `,` in a multi-line field list
  y: int
        ^
  hint: a field list spanning lines ends every item with `,`, the last one included
apps/repos.afkd:9:3: error: field "path" is declared twice
  path:   string,
  ^^^^
  note: the first is here (apps/repos.afkd:7)
apps/repos.afkd:19:3: error: a struct is declared at the top level, not in a template for
  Tpl[name] :: struct { x: int }
  ^^^^^^^^^
  hint: move it out of the for: a struct is a type, and has one name
"##,
    );
}

#[test]
fn a_struct_literal_builds_a_value() {
    // `Name{` on the literal's line is a literal, so a condition needs no
    // parentheses around one, and `if ok {` is still a block.
    let src = r#"package main
X :: Repo{ path: "/srv", branch: MASTER, checks: [ "cargo test" ] }
Y :: shared.Remote{
  name: "日本",
  url:  "https://git.example/日本.git",
}
p :: proc(ok: bool, repo: Repo, repos: list[Repo]) {
  if ok {
    $ echo yes
  }
  if repo == Repo{ path: "/srv", branch: "main", checks: [ ] } {
    $ echo same
  }
  for r in [ Repo{ path: "/a", branch: "b", checks: [ ] } ] {
    $ echo #{r.path}
  }
  empty := Repo{}
  spaced := Repo {
    path: "/srv/spaced",
    branch: "main",
    checks: [ ],
  }
}
"#;
    assert_text(&parse_diagnostics(src), "");
    assert_text(
        &tree(src),
        r##"package main
X :: Repo{path: "/srv", branch: MASTER, checks: ["cargo test"]}
Y :: shared.Remote{name: "日本", url: "https://git.example/日本.git"}
p :: proc(ok: bool, repo: Repo, repos: list[Repo])
  if ok
    $ echo yes
  if (repo == Repo{path: "/srv", branch: "main", checks: []})
    $ echo same
  for r in [Repo{path: "/a", branch: "b", checks: []}]
    $ echo #{r.path}
  empty := Repo{}
  spaced := Repo{path: "/srv/spaced", branch: "main", checks: []}
"##,
    );

    let dir = config_dir(&[
        (
            "daemon.afkd",
            r##"package main
import "shared"

MASTER :: "master"

Repo :: struct {
  path:   string,
  branch: string,
  checks: list[string],
}

afkd_repo :: Repo{ path: "/srv/日本/afkd", branch: MASTER, checks: [ "cargo test" ] }
PATH      :: afkd_repo.path
CHECK     :: afkd_repo.checks[0]
ORIGIN    :: shared.Remote{ name: "origin", url: "https://git.example/#{afkd_repo.branch}" }
SAME      :: afkd_repo == Repo{ path: PATH, branch: "master", checks: [ CHECK ] }
repos     :: [ afkd_repo, Repo{ path: "/srv/mirror \"β\"", branch: "main", checks: [ ] } ]

for r in repos {
  paths[r.branch] :: r.path
}

site :: service(daily) {
  at [ "09:00" ]
  work_dir afkd_repo.path
  on_run(run) {
    local := afkd_repo
    local.checks += [ "cargo doc" ]
    $ echo #{local.path} #{ORIGIN.url} #{paths.main}
  }
}
"##,
        ),
        SHARED,
    ]);
    assert_typecheck(dir.path(), &[], &[], "");
    let program = load_dir(dir.path(), &[]);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    assert_text(
        &values(&resolved, "main"),
        r##"CHECK [CHECK] = "cargo test"
MASTER [MASTER] = "master"
ORIGIN [ORIGIN] = shared.Remote{ name: "origin", url: "https://git.example/master" }
PATH [PATH] = "/srv/日本/afkd"
Repo [Repo] = -
SAME [SAME] = true
afkd_repo [afkd_repo] = Repo{ branch: "master", checks: [ "cargo test" ], path: "/srv/日本/afkd" }
paths[main] [paths.main] (r = Repo{ branch: "main", checks: [ ], path: "/srv/mirror \"β\"" }) = "/srv/mirror \"β\""
paths[master] [paths.master] (r = Repo{ branch: "master", checks: [ "cargo test" ], path: "/srv/日本/afkd" }) = "/srv/日本/afkd"
repos [repos] = [ Repo{ branch: "master", checks: [ "cargo test" ], path: "/srv/日本/afkd" }, Repo{ branch: "main", checks: [ ], path: "/srv/mirror \"β\"" } ]
site [site] = -
"##,
    );

    // A field's value has the field's type, and a map is not a struct.
    assert_apps(
        r#"MASTER :: "master"
bad :: Repo{ path: 42, branch: MASTER, checks: "cargo test" }

build :: proc(repo: Repo) {
  $ echo #{repo.path}
}

site :: service(daily) {
  at [ "09:00" ]
  on_run(run) {
    build({ path: "/srv", branch: "main" })
    build({ })
  }
}
"#,
        r##"apps/repos.afkd:5:20: error: expected string, found int
bad :: Repo{ path: 42, branch: MASTER, checks: "cargo test" }
                   ^^
apps/repos.afkd:5:48: error: expected list[string], found string
bad :: Repo{ path: 42, branch: MASTER, checks: "cargo test" }
                                               ^^^^^^^^^^^^
apps/repos.afkd:14:11: error: expected Repo, found map[string]
    build({ path: "/srv", branch: "main" })
          ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  note: parameter repo of build is declared here (apps/repos.afkd:7)
  hint: build a Repo with Repo{ … }
apps/repos.afkd:15:11: error: expected Repo, found map
    build({ })
          ^^^
  note: parameter repo of build is declared here (apps/repos.afkd:7)
  hint: build a Repo with Repo{ … }
"##,
    );
}

#[test]
fn every_field_is_required() {
    assert_apps(
        r#"one  :: Repo{ path: "/srv/日本", branch: "main" }
two  :: Repo{
  path: "/srv",
}
none :: Repo{}

remote :: proc() -> shared.Remote {
  return shared.Remote{ name: "origin" }
}
"#,
        r##"apps/repos.afkd:4:9: error: Repo is missing field "checks"
one  :: Repo{ path: "/srv/日本", branch: "main" }
        ^^^^
  hint: every field is required; struct fields have no defaults
apps/repos.afkd:5:9: error: Repo is missing fields "branch" and "checks"
two  :: Repo{
        ^^^^
  hint: every field is required; struct fields have no defaults
apps/repos.afkd:8:9: error: Repo is missing fields "path", "branch" and "checks"
none :: Repo{}
        ^^^^
  hint: every field is required; struct fields have no defaults
apps/repos.afkd:11:10: error: Remote is missing field "url"
  return shared.Remote{ name: "origin" }
         ^^^^^^^^^^^^^
  hint: every field is required; struct fields have no defaults
"##,
    );
}

#[test]
fn an_unknown_field_is_an_error() {
    assert_apps(
        r#"near :: Repo{ pth: "/srv", branch: "main", checks: [ ] }
far  :: Repo{ path: "/srv", branch: "main", checks: [ ], zzzzzz: 1 }
dup  :: Repo{ path: "/srv", path: "/srv/2", branch: "main", checks: [ ] }

branch :: proc(repo: Repo) -> string {
  return repo.brnch
}
"#,
        r##"apps/repos.afkd:4:9: error: Repo is missing field "path"
near :: Repo{ pth: "/srv", branch: "main", checks: [ ] }
        ^^^^
  hint: every field is required; struct fields have no defaults
apps/repos.afkd:4:15: error: Repo has no field "pth"
near :: Repo{ pth: "/srv", branch: "main", checks: [ ] }
              ^^^
  hint: did you mean "path"?
apps/repos.afkd:5:58: error: Repo has no field "zzzzzz"
far  :: Repo{ path: "/srv", branch: "main", checks: [ ], zzzzzz: 1 }
                                                         ^^^^^^
  note: its fields are path, branch, checks
apps/repos.afkd:6:29: error: field "path" is set twice
dup  :: Repo{ path: "/srv", path: "/srv/2", branch: "main", checks: [ ] }
                            ^^^^
  note: the first is here (apps/repos.afkd:6)
apps/repos.afkd:9:15: error: Repo has no field "brnch"
  return repo.brnch
              ^^^^^
  hint: did you mean "branch"?
"##,
    );
}

#[test]
fn struct_fields_have_no_defaults() {
    assert_text(
        &parse_diagnostics(
            r#"package main
Repo :: struct {
  path:   string,
  branch: string = "master",
  checks := [ "cargo test" ],
}
"#,
        ),
        r##"kanban/kanban.afkd:4:18: error: struct fields have no defaults
  branch: string = "master",
                 ^^^^^^^^^^
  hint: every field is required: set it in each literal, and share a value through a constant, as in branch: MASTER
kanban/kanban.afkd:5:10: error: struct fields have no defaults
  checks := [ "cargo test" ],
         ^^^^^^^^^^^^^^^^^^^
  hint: every field is required: set it in each literal, and share a value through a constant, as in branch: MASTER
"##,
    );
}

#[test]
fn structs_compare_by_fields() {
    assert_apps(
        r#"Node :: struct { name: string, kids: list[Node] }
Nested :: struct { repo: Repo, tags: map[string] }

same :: proc(a: Repo, b: Repo, repos: list[Repo], n: Nested, m: Nested, x: Node, y: Node) -> bool {
  return a == b && a != Repo{ path: "/srv", branch: "main", checks: [ ] } && a in repos && n == m && x != y
}
"#,
        "",
    );
    assert_apps(
        r#"Job :: struct { name: string, run: afkd.Run }
Other :: struct { path: string, branch: string, checks: list[string] }

compare :: proc(a: Repo, o: Other, j: Job, k: Job) {
  if a == "x" {
    $ echo string
  }
  if a == o {
    $ echo other
  }
  if j == k {
    $ echo job
  }
}
"#,
        r##"apps/repos.afkd:8:6: error: cannot compare Repo with string
  if a == "x" {
     ^^^^^^^^
apps/repos.afkd:11:6: error: cannot compare Repo with Other
  if a == o {
     ^^^^^^
apps/repos.afkd:14:6: error: Job values cannot be compared
  if j == k {
     ^^^^^^
"##,
    );
}

#[test]
fn interpolating_a_struct_is_an_error_but_a_field_is_not() {
    assert_apps(
        r##"afkd_repo :: Repo{ path: "/srv/日本/afkd", branch: "main", checks: [ ] }
LABEL :: "repo #{afkd_repo}"
PATH  :: "#{afkd_repo.path}/target"

report :: proc(repo: Repo) {
  $ echo #{repo}
  line := "building #{repo} at #{repo.path}"
  $ echo #{repo.path} #{repo.branch} #{len(repo.checks)} #{line}
}
"##,
        r##"apps/repos.afkd:5:18: error: cannot interpolate a Repo
LABEL :: "repo #{afkd_repo}"
                 ^^^^^^^^^
  hint: interpolate one of its fields: #{afkd_repo.<field>}
apps/repos.afkd:9:12: error: cannot interpolate a Repo
  $ echo #{repo}
           ^^^^
  hint: interpolate one of its fields: #{repo.<field>}
apps/repos.afkd:10:23: error: cannot interpolate a Repo
  line := "building #{repo} at #{repo.path}"
                      ^^^^
  hint: interpolate one of its fields: #{repo.<field>}
"##,
    );
}

#[test]
fn a_struct_constant_is_immutable_and_a_struct_is_a_type() {
    assert_apps(
        r#"afkd_repo :: Repo{ path: "/srv", branch: "main", checks: [ ] }
TYPE :: Repo

touch :: proc(repo: Repo) {
  afkd_repo.branch = "next"
  repo.branch = "next"
  Repo = afkd_repo
  r := Repo
  Repo(afkd_repo)
  $ echo #{repo.branch} #{len(r)}
}
"#,
        r##"apps/repos.afkd:5:9: error: struct "Repo" is a type, not a value
TYPE :: Repo
        ^^^^
  hint: build one with Repo{ … }
apps/repos.afkd:8:3: error: cannot assign to constant "afkd_repo"
  afkd_repo.branch = "next"
  ^^^^^^^^^^^^^^^^
  hint: constants are immutable; copy it into a local with :=
apps/repos.afkd:10:3: error: cannot assign to struct "Repo"
  Repo = afkd_repo
  ^^^^
  hint: a struct is a type
apps/repos.afkd:11:8: error: struct "Repo" is a type, not a value
  r := Repo
       ^^^^
  hint: build one with Repo{ … }
apps/repos.afkd:12:3: error: struct "Repo" is not callable
  Repo(afkd_repo)
  ^^^^
  note: only procs, prelude functions, std functions and plugin actions are called
"##,
    );
}

#[test]
fn a_type_name_is_a_struct_or_an_error() {
    // Unknown bare and qualified type names, a local-only type as a field's, and
    // literals of what is not a struct.
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r#"package main
import "shared"

Repo :: struct { path: string }
Wrap :: struct { result: afkd.Result, scopes: map[afkd.Scope] }

a :: proc(x: float) { }
b :: proc(x: strng) { }
c :: proc(x: Rpo) { }
d :: proc(x: shared.Rmote) { }
e :: proc(x: list[repo]) { }

f :: Rpo{ path: "/srv" }
g :: int{ x: 1 }
h :: afkd.Run{ id: "r-1" }

site :: service(daily) {
  at [ "09:00" ]
  on_run(run: float) { }
}
"#,
        ),
        SHARED,
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:5:26: error: afkd.Result cannot be a struct field's type
Wrap :: struct { result: afkd.Result, scopes: map[afkd.Scope] }
                         ^^^^^^^^^^^
  hint: afkd.Result, afkd.Process_Result, the reply types and afkd.Scope exist only as locals; pass or return the field you need, such as r.ok
daemon.afkd:5:51: error: afkd.Scope cannot be a struct field's type
Wrap :: struct { result: afkd.Result, scopes: map[afkd.Scope] }
                                                  ^^^^^^^^^^
  hint: afkd.Result, afkd.Process_Result, the reply types and afkd.Scope exist only as locals; pass or return the field you need, such as r.ok
daemon.afkd:7:14: error: unknown type "float"
a :: proc(x: float) { }
             ^^^^^
  hint: the types are int, bool, string, duration, list[T], map[T], a choice such as "a" | "b", a struct of this package or an imported one, and qualified types: afkd types such as afkd.Agent, and a plugin's handle types such as kanban.Card
daemon.afkd:8:14: error: unknown type "strng"
b :: proc(x: strng) { }
             ^^^^^
  hint: did you mean "string"?
daemon.afkd:9:14: error: unknown type "Rpo"
c :: proc(x: Rpo) { }
             ^^^
  hint: did you mean "Repo"?
daemon.afkd:10:14: error: unknown type "shared.Rmote"
d :: proc(x: shared.Rmote) { }
             ^^^^^^^^^^^^
  hint: did you mean "shared.Remote"?
daemon.afkd:11:19: error: unknown type "repo"
e :: proc(x: list[repo]) { }
                  ^^^^
  hint: did you mean "Repo"?
daemon.afkd:13:6: error: unknown type "Rpo"
f :: Rpo{ path: "/srv" }
     ^^^
  hint: did you mean "Repo"?
daemon.afkd:14:6: error: int is not a struct
g :: int{ x: 1 }
     ^^^
  hint: a literal Name{ field: value } builds a struct, declared with Name :: struct { … }
daemon.afkd:19:15: error: unknown type "float"
  on_run(run: float) { }
              ^^^^^
  hint: the types are int, bool, string, duration, list[T], map[T], a choice such as "a" | "b", a struct of this package or an imported one, and qualified types: afkd types such as afkd.Agent, and a plugin's handle types such as kanban.Card
daemon.afkd:15:6: error: an afkd.Run cannot be built from a literal
h :: afkd.Run{ id: "r-1" }
     ^^^^^^^^^^^^^^^^^^^^^
  hint: afkd values come from slot parameters, calls and sends
"##,
    );
}
