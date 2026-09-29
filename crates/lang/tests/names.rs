//! Name resolution over real config trees (lang-v2 §2.4, §2.5, §3.5, §7.2, §7.3,
//! §16.1, §16.2): every §18.2 "Names" check and the per-file plugin rules, each as the
//! full §18.1 text a user reads, the loader's diagnostics first.

mod support;

use std::path::Path;

use afkd_lang::{resolve, ImportedPlugin, PluginShape, TopName};
use support::{assert_check, config_dir, env_of, load_dir, provider, with_env};

/// The main file of a tree whose package `afkd` holds the files under test.
const MAIN: (&str, &str) = ("main.afkd", "package main\nimport \"afkd\"\n");

/// The environment §24's selfdev fixture reads.
const SELFDEV_ENV: [(&str, &str); 4] = [
    ("HOME", "/home/user"),
    ("KANBAN_API_KEY", "key"),
    ("KANBAN_TOKEN", "token"),
    ("GH_TOKEN", "ghp_x"),
];

#[test]
fn the_selfdev_fixture_resolves_clean() {
    // §24's tree: enum words (`effort high`, `network host`, `instances auto`,
    // `at=top`), `run.*`, `shared.develop`, plugin members, `for _` and `env.*` reads
    // in constants, settings and interpolations.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/selfdev");
    let installed = [provider(&root, "@test/kanban")];
    assert_check(&root, &installed, &SELFDEV_ENV, "");

    let program = load_dir(&root, &installed);
    let env = env_of(&SELFDEV_ENV);
    let resolved = resolve(&program, &with_env(&installed, &env));
    let identity = |pkg: &str, name: &str| match &resolved.packages[pkg].names[name] {
        TopName::Decl(decl) => decl.identity.clone(),
        TopName::Group(_) => panic!("{name} is templated"),
    };
    assert_eq!(identity("afkd", "builder"), "afkd.builder");
    assert_eq!(identity("shared", "develop"), "shared.develop");
    let selfdev = program.packages["afkd"].files[0].id;
    let scope = &resolved.files[&selfdev];
    assert_eq!(scope.packages.iter().collect::<Vec<_>>(), ["shared"]);
    assert_eq!(
        scope.plugins["kanban"],
        ImportedPlugin {
            install: "@test/kanban".into(),
            shape: Some(PluginShape::Provider),
        }
    );

    // Without GH_TOKEN in the daemon's environment, its read is the one error.
    assert_check(
        &root,
        &installed,
        &SELFDEV_ENV[..3],
        r#"afkd/selfdev.afkd:20:13: error: environment variable GH_TOKEN is not set
GH_TOKEN :: env.GH_TOKEN
            ^^^^^^^^^^^^
  hint: set it in the daemon's environment, or give a default: env.GH_TOKEN ?? "…"
"#,
    );
}

#[test]
fn undefined_names_suggest_the_nearest() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/agents.afkd",
            "package afkd\n\nbuilder :: agent(claude) { model \"opus\" }\nREPO    :: \"/srv/afkd\"\n",
        ),
        (
            "afkd/procs.afkd",
            r#"package afkd

gate :: proc(phase: string) {
  verdict := "pending"
  buidler <- "go"
  $ echo #{phse} #{verdcit}
  path := repo
  other := xyzzy
  prompt := `
    日本語の説明 #{nope}
    `
}
"#,
        ),
    ]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r#"afkd/procs.afkd:5:3: error: unknown name "buidler"
  buidler <- "go"
  ^^^^^^^
  hint: did you mean "builder" (afkd/agents.afkd:3)?
afkd/procs.afkd:6:12: error: unknown name "phse"
  $ echo #{phse} #{verdcit}
           ^^^^
  hint: did you mean "phase" (afkd/procs.afkd:3)?
afkd/procs.afkd:6:20: error: unknown name "verdcit"
  $ echo #{phse} #{verdcit}
                   ^^^^^^^
  hint: did you mean "verdict" (afkd/procs.afkd:4)?
afkd/procs.afkd:7:11: error: unknown name "repo"
  path := repo
          ^^^^
  hint: did you mean "REPO" (afkd/agents.afkd:4)?
afkd/procs.afkd:8:12: error: unknown name "xyzzy"
  other := xyzzy
           ^^^^^
afkd/procs.afkd:10:14: error: unknown name "nope"
    日本語の説明 #{nope}
                   ^^^^
"#,
    );
}

#[test]
fn unknown_members_of_packages_and_expansions() {
    let dir = config_dir(&[
        MAIN,
        ("shared/queues.afkd", "package shared\ndevelop :: queue\n"),
        (
            "afkd/hooks.afkd",
            r#"package afkd
import "shared"

repos :: { blog: 1, api: 2 }
for repo, _ in repos {
  hooks[repo] :: service(webhook) { secret "s" }
}
for i in 0..<3 {
  copies[i] :: queue
}

develop :: service(manual) {
  queue shared.develp
  on_run {
    svc.run(hooks.blgo)
    svc.run(hooks.shop)
    svc.run(hooks[repo_name()])
    x := copies.3
  }
}
"#,
        ),
    ]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r#"afkd/hooks.afkd:13:16: error: package shared has no name "develp"
  queue shared.develp
               ^^^^^^
  hint: did you mean "develop" (shared/queues.afkd:2)?
afkd/hooks.afkd:15:19: error: hooks has no expansion "blgo"
    svc.run(hooks.blgo)
                  ^^^^
  hint: did you mean "blog"?
afkd/hooks.afkd:16:19: error: hooks has no expansion "shop"
    svc.run(hooks.shop)
                  ^^^^
  note: its expansions are api, blog
afkd/hooks.afkd:17:19: error: unknown name "repo_name"
    svc.run(hooks[repo_name()])
                  ^^^^^^^^^
afkd/hooks.afkd:18:17: error: copies has no expansion "3"
    x := copies.3
                ^
  note: its expansions are 0, 1, 2
"#,
    );
}

#[test]
fn a_plugin_or_package_not_imported_in_this_file() {
    // Two files of one package: only the first imports the plugin and `shared`.
    let dir = config_dir(&[
        MAIN,
        ("shared/queues.afkd", "package shared\ndevelop :: queue\n"),
        (
            "afkd/a.afkd",
            r#"package afkd
import "shared"
import "@test/kanban"

develop :: service(kanban) {
  queue shared.develop
  on_claim { kanban.move_to("In Progress", at=top) }
}
"#,
        ),
        (
            "afkd/b.afkd",
            r#"package afkd

discuss :: service(kanban) {
  queue shared.develop
  on_run { kanban.comment("hi") }
}
reviewer :: agent(kanban.fast) { }
"#,
        ),
        (
            "afkd/c.afkd",
            "package afkd\n\ntriage :: service(acme) { }\n",
        ),
    ]);
    let installed = [
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@acme/kanban"),
        provider(dir.path(), "@test/acme"),
    ];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"afkd/b.afkd:3:20: error: unknown service kind "kanban"
discuss :: service(kanban) {
                   ^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@test/kanban" or import "@acme/kanban"
afkd/b.afkd:4:9: error: unknown name "shared"
  queue shared.develop
        ^^^^^^
  hint: package shared is not imported in this file: add import "shared"
afkd/b.afkd:5:12: error: unknown name "kanban"
  on_run { kanban.comment("hi") }
           ^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@test/kanban" or import "@acme/kanban"
afkd/b.afkd:7:19: error: unknown agent kind "kanban.fast"
reviewer :: agent(kanban.fast) { }
                  ^^^^^^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@test/kanban" or import "@acme/kanban"
afkd/c.afkd:3:19: error: unknown service kind "acme"
triage :: service(acme) { }
                  ^^^^
  hint: no plugin named acme is imported in this file: add import "@test/acme"
"#,
    );
}

#[test]
fn duplicates_across_files_and_case_only_duplicates() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/a.afkd",
            "package afkd\nREPO :: \"/a\"\ndevelop :: queue\nfor r in [ \"x\" ] {\n  hooks[r] :: queue\n}\n",
        ),
        (
            "afkd/b.afkd",
            r#"package afkd
develop :: queue { slots 2 }
repo    :: "/b"
hooks   :: 3
Hooks   :: 4
for r in [ "y" ] {
  hooks[r] :: queue
}
gate :: proc(phase: string, phase: string, Phase: string) {
  x := 1
  x := 2
  X := 3
  { x2 := 1 }
  { x2 := 2 }
}
"#,
        ),
    ]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r#"afkd/b.afkd:2:1: error: "develop" is declared twice in package afkd
develop :: queue { slots 2 }
^^^^^^^
  note: first declared here (afkd/a.afkd:3)
afkd/b.afkd:3:1: error: "repo" and "REPO" differ only in case
repo    :: "/b"
^^^^
  note: "REPO" is declared here (afkd/a.afkd:2)
  hint: names are case-sensitive but must not differ only in case; rename one
afkd/b.afkd:4:1: error: "hooks" is declared twice in package afkd
hooks   :: 3
^^^^^
  note: first declared here (afkd/a.afkd:5)
afkd/b.afkd:5:1: error: "Hooks" and "hooks" differ only in case
Hooks   :: 4
^^^^^
  note: "hooks" is declared here (afkd/a.afkd:5)
  hint: names are case-sensitive but must not differ only in case; rename one
afkd/b.afkd:9:29: error: parameter "phase" is declared twice
gate :: proc(phase: string, phase: string, Phase: string) {
                            ^^^^^
  note: the first is here (afkd/b.afkd:9)
afkd/b.afkd:9:44: error: "Phase" and "phase" differ only in case
gate :: proc(phase: string, phase: string, Phase: string) {
                                           ^^^^^
  note: "phase" is declared here (afkd/b.afkd:9)
  hint: names are case-sensitive but must not differ only in case; rename one
afkd/b.afkd:11:3: error: "x" is already declared in this block
  x := 2
  ^
  note: the first is here (afkd/b.afkd:10)
  hint: use `=` to reassign
afkd/b.afkd:12:3: error: "X" and "x" differ only in case
  X := 3
  ^
  note: "x" is declared here (afkd/b.afkd:10)
  hint: names are case-sensitive but must not differ only in case; rename one
"#,
    );
}

#[test]
fn reserved_words_are_not_names() {
    let dir = config_dir(&[
        (
            "main.afkd",
            r#"package main
import "fs"
import "@test/kanban" as sh

queue :: 3
if :: 3
_ :: 4
for sandbox, _ in { a: 1 } {
  env[sandbox] :: 1
}
gate :: proc(len: int) {
  git := 1
  for run in [ 1 ] { }
  _ := 3
  x := _
  for _ in 0..<3 { }
}
"#,
        ),
        ("fs/files.afkd", "package fs\n"),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"main.afkd:6:1: error: expected a declaration, found `if`
if :: 3
^^
main.afkd:3:26: error: "as" is only for a leaf clash: no other plugin imported in this file has the leaf kanban
import "@test/kanban" as sh
                         ^^
  hint: drop "as sh" and use it as kanban
main.afkd:3:26: error: "sh" is a reserved word and cannot be a name
import "@test/kanban" as sh
                         ^^
  hint: pick another name
main.afkd:5:1: error: "queue" is a reserved word and cannot be a name
queue :: 3
^^^^^
  hint: pick another name
main.afkd:7:1: error: "_" discards a value and binds only in a for
_ :: 4
^
main.afkd:8:5: error: "sandbox" is a reserved word and cannot be a name
for sandbox, _ in { a: 1 } {
    ^^^^^^^
  hint: pick another name
main.afkd:9:3: error: "env" is a reserved word and cannot be a name
  env[sandbox] :: 1
  ^^^
  hint: pick another name
main.afkd:11:14: error: "len" is a reserved word and cannot be a name
gate :: proc(len: int) {
             ^^^
  hint: pick another name
main.afkd:12:3: error: "git" is a reserved word and cannot be a name
  git := 1
  ^^^
  hint: pick another name
main.afkd:13:7: error: "run" is a reserved word and cannot be a name
  for run in [ 1 ] { }
      ^^^
  hint: pick another name
main.afkd:14:3: error: "_" discards a value and binds only in a for
  _ := 3
  ^
main.afkd:15:8: error: "_" cannot be read
  x := _
       ^
  hint: bind a name in the for to use the value
fs/files.afkd:1:9: error: "fs" is a reserved word and cannot be a name
package fs
        ^^
  hint: pick another name
"#,
    );
}

#[test]
fn no_shadowing() {
    let dir = config_dir(&[
        (
            "main.afkd",
            r#"package main
import "shared"
import "@test/kanban"

REPO :: "/srv"
for repo in [ "blog" ] {
  deploy[repo] :: proc(target: string) {
    target := "x"
    step := 1
    {
      step := 2
    }
    REPO := 2
    repo := 3
    shared := 4
    kanban := 5
    fresh := fresh
  }
}
"#,
        ),
        ("shared/queues.afkd", "package shared\n"),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"main.afkd:8:5: error: "target" is already declared
    target := "x"
    ^^^^^^
  note: the parameter target is here (main.afkd:7)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
main.afkd:11:7: error: "step" is already declared
      step := 2
      ^^^^
  note: the local step is here (main.afkd:9)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
main.afkd:13:5: error: "REPO" is already declared
    REPO := 2
    ^^^^
  note: the top-level REPO is here (main.afkd:5)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
main.afkd:14:5: error: "repo" is already declared
    repo := 3
    ^^^^
  note: the loop variable repo is here (main.afkd:6)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
main.afkd:15:5: error: "shared" is already declared
    shared := 4
    ^^^^^^
  note: the imported package shared is here (main.afkd:2)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
main.afkd:16:5: error: "kanban" is already declared
    kanban := 5
    ^^^^^^
  note: the imported plugin kanban is here (main.afkd:3)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
main.afkd:17:14: error: unknown name "fresh"
    fresh := fresh
             ^^^^^
"#,
    );
}

#[test]
fn assignments_to_what_cannot_change() {
    let dir = config_dir(&[
        (
            "main.afkd",
            r#"package main
import "shared"
import "@test/kanban"

REPO  :: "/srv"
sites :: { blog: "/srv/blog" }
GIT_WRITES :: [ "Bash(git push *)" ]
builder :: agent(claude) { }
gate :: proc() { }
for repo in [ "blog" ] {
  deploy[repo] :: proc(target: string) {
    REPO = "/x"
    sites.blog = "/x"
    GIT_WRITES += [ "Bash(git reset *)" ]
    builder = 1
    gate = 1
    repo = "x"
    for i in [ 1 ] { i += 1 }
    deploy = 1
    shared.X = 1
    kanban.me = 1
    fs.root = 1
    sh = 1
    m := { k: 1 }
    m.k = 2
    xs := [ 1 ]
    xs[0] = 2
    xs[nope] = 3
    target = "y"
  }
}
"#,
        ),
        ("shared/consts.afkd", "package shared\nX :: 1\n"),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"main.afkd:12:5: error: cannot assign to constant "REPO"
    REPO = "/x"
    ^^^^
  hint: constants are immutable; copy it into a local with :=
main.afkd:13:5: error: cannot assign to constant "sites"
    sites.blog = "/x"
    ^^^^^^^^^^
  hint: constants are immutable; copy it into a local with :=
main.afkd:14:5: error: cannot assign to constant "GIT_WRITES"
    GIT_WRITES += [ "Bash(git reset *)" ]
    ^^^^^^^^^^
  hint: constants are immutable; copy it into a local with :=
main.afkd:15:5: error: cannot assign to agent "builder"
    builder = 1
    ^^^^^^^
  hint: definitions are fixed at load
main.afkd:16:5: error: cannot assign to proc "gate"
    gate = 1
    ^^^^
  hint: definitions are fixed at load
main.afkd:17:5: error: cannot assign to loop variable "repo"
    repo = "x"
    ^^^^
  hint: copy it into a local with :=
main.afkd:18:22: error: cannot assign to loop variable "i"
    for i in [ 1 ] { i += 1 }
                     ^
  hint: copy it into a local with :=
main.afkd:19:5: error: cannot assign to template "deploy"
    deploy = 1
    ^^^^^^
  hint: definitions are fixed at load
main.afkd:20:5: error: cannot assign to a name of package "shared"
    shared.X = 1
    ^^^^^^^^
main.afkd:21:5: error: cannot assign to a name of plugin "kanban"
    kanban.me = 1
    ^^^^^^^^^
main.afkd:22:5: error: cannot assign to a name of std namespace "fs"
    fs.root = 1
    ^^^^^^^
main.afkd:23:5: error: cannot assign to prelude function "sh"
    sh = 1
    ^^
main.afkd:28:8: error: unknown name "nope"
    xs[nope] = 3
       ^^^^
"#,
    );
}

#[test]
fn plugin_names_per_file() {
    let dir = config_dir(&[
        (
            "main.afkd",
            r#"package main
import "afkd"
import "shared"
import "@test/kanban" as k2
import "@test/shared"
import "@test/git"
import "@test/kanban"
import "shared"
"#,
        ),
        ("shared/queues.afkd", "package shared\n"),
        (
            "afkd/clash.afkd",
            r#"package afkd
import "@test/kanban"
import "@acme/kanban"

develop :: service(kanban) { on_run { kanban.move_to("Review", at=top) } }
"#,
        ),
        (
            "afkd/renamed.afkd",
            r#"package afkd
import "@test/kanban"
import "@acme/kanban" as acme_kanban

review :: service(acme_kanban.pr) {
  on_run {
    acme_kanban.comment("hi")
    kanban.comment("hi")
  }
}
"#,
        ),
        (
            "afkd/other.afkd",
            "package afkd\nimport \"@test/other\"\n\nother :: \"a top-level name\"\n",
        ),
    ]);
    let installed = [
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@acme/kanban"),
        provider(dir.path(), "@test/shared"),
        provider(dir.path(), "@test/git"),
        provider(dir.path(), "@test/other"),
    ];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"main.afkd:4:26: error: "as" is only for a leaf clash: no other plugin imported in this file has the leaf kanban
import "@test/kanban" as k2
                         ^^
  hint: drop "as k2" and use it as kanban
main.afkd:5:1: error: plugin name "shared" is also a package imported in this file
import "@test/shared"
^^^^^^^^^^^^^^^^^^^^^
  note: the package import is here (main.afkd:3)
main.afkd:6:1: error: plugin name "git" is a std namespace
import "@test/git"
^^^^^^^^^^^^^^^^^^
  hint: import it under another name: import "@test/git" as test_git
main.afkd:7:1: error: "@test/kanban" is imported twice in this file
import "@test/kanban"
^^^^^^^^^^^^^^^^^^^^^
  note: the first is here (main.afkd:4)
main.afkd:8:1: error: package "shared" is imported twice in this file
import "shared"
^^^^^^^^^^^^^^^
  note: the first is here (main.afkd:3)
afkd/clash.afkd:3:1: error: two plugins imported in this file are both named kanban
import "@acme/kanban"
^^^^^^^^^^^^^^^^^^^^^
  note: the first is here (afkd/clash.afkd:2)
  hint: rename all but one with as, as in import "@acme/kanban" as acme_kanban
afkd/other.afkd:2:1: error: "other" is both a top-level name of package afkd and a name imported in this file
import "@test/other"
^^^^^^^^^^^^^^^^^^^^
  note: the declaration is here (afkd/other.afkd:4)
"#,
    );

    // The legal clash binds each plugin under its own name.
    let program = load_dir(dir.path(), &installed);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&installed, &env));
    let renamed = program.packages["afkd"]
        .files
        .iter()
        .find(|f| program.source(f.id).path() == "afkd/renamed.afkd")
        .unwrap()
        .id;
    let plugins: Vec<(&str, &str)> = resolved.files[&renamed]
        .plugins
        .iter()
        .map(|(name, p)| (name.as_str(), p.install.as_str()))
        .collect();
    assert_eq!(
        plugins,
        [("acme_kanban", "@acme/kanban"), ("kanban", "@test/kanban")]
    );
}

#[test]
fn kinds_resolve_to_compiled_in_kinds_or_imported_plugins() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/kinds.afkd",
            r#"package afkd
import "@test/kanban"

a :: service(intervall) { }
b :: agent(clade) { }
c :: service(interval.x) { }
d :: service(kanban.pr) { }
e :: agent(kanban) { }
f :: proc(worker: agent(gpt)) { }
g :: service(zzzzzz) { }
"#,
        ),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"afkd/kinds.afkd:4:14: error: unknown service kind "intervall"
a :: service(intervall) { }
             ^^^^^^^^^
  hint: did you mean "interval"?
afkd/kinds.afkd:5:12: error: unknown agent kind "clade"
b :: agent(clade) { }
           ^^^^^
  hint: did you mean "claude"?
afkd/kinds.afkd:6:14: error: unknown service kind "interval.x"
c :: service(interval.x) { }
             ^^^^^^^^^^
  hint: compiled-in service kinds are interval, daily, hourly, monthly, fswatch, webhook and manual; a plugin adds its kinds where it is imported
afkd/kinds.afkd:9:25: error: unknown agent kind "gpt"
f :: proc(worker: agent(gpt)) { }
                        ^^^
  hint: compiled-in agent kinds are claude and codex; a plugin adds its kinds where it is imported
afkd/kinds.afkd:10:14: error: unknown service kind "zzzzzz"
g :: service(zzzzzz) { }
             ^^^^^^
  hint: compiled-in service kinds are interval, daily, hourly, monthly, fswatch, webhook and manual; a plugin adds its kinds where it is imported
"#,
    );
}

#[test]
fn enum_words_only_where_a_schema_can_take_them() {
    // A bare word is left to the schema check as a setting's whole value, an item of
    // a list that is one, or a whole argument of a std or plugin call; elsewhere it is
    // an unknown name.
    let dir = config_dir(&[(
        "main.afkd",
        r#"package main
import "@test/kanban"

gate :: proc(level: string) { }
builder :: agent(claude) {
  effort hihg
  days   [ mon, tue, "wed" ]
  on_stop {
    kanban.move_to("Review", at=tpo)
    gate(hihg)
    level := hihg
    items := [ hihg ]
  }
  env { MODE: hihg }
}
"#,
    )]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"main.afkd:10:10: error: unknown name "hihg"
    gate(hihg)
         ^^^^
main.afkd:11:14: error: unknown name "hihg"
    level := hihg
             ^^^^
main.afkd:12:16: error: unknown name "hihg"
    items := [ hihg ]
               ^^^^
main.afkd:14:15: error: unknown name "hihg"
  env { MODE: hihg }
              ^^^^
"#,
    );
}

#[test]
fn namespaces_are_not_values() {
    let dir = config_dir(&[
        (
            "main.afkd",
            r#"package main
import "shared"
import "@test/kanban"

gate :: proc() {
  a := shared
  b := kanban
  c := fs
  d := shared[1]
  e := len
}
"#,
        ),
        ("shared/queues.afkd", "package shared\n"),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"main.afkd:6:8: error: package shared is not a value
  a := shared
       ^^^^^^
  hint: name one of its members, as in shared.<name>
main.afkd:7:8: error: plugin kanban is not a value
  b := kanban
       ^^^^^^
  hint: name one of its members, as in kanban.<name>
main.afkd:8:8: error: std namespace fs is not a value
  c := fs
       ^^
  hint: name one of its members, as in fs.<name>
main.afkd:9:8: error: package shared is not a value
  d := shared[1]
       ^^^^^^
  hint: name one of its members, as in shared.<name>
"#,
    );
}
