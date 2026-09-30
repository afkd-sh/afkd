//! Naming conventions (lang-v2 §2.4): `Ada_Case` types, `UPPER_SNAKE` constants and
//! `lower_snake` everything else declared, each misnamed declaration a golden of the full
//! §18.1 text with the corrected spelling as its hint, and a clean pass over every v2
//! file in the repo.

mod support;

use std::fs;
use std::path::{Path, PathBuf};

use afkd_lang::{naming, parse, SourceFile};
use support::{assert_check, assert_typecheck, config_dir, provider};

/// The kanban tracker's settings, which a `service(kanban)` needs.
const BOARD: &str =
    r#"board "https://kanban.example/b/1"; api_key "k"; token "t"; pick_from "Up for Grabs""#;

#[test]
fn types_are_ada_case() {
    // A misnamed struct still names its type, so its uses report nothing more.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"package main

myRepo      :: struct { path: string }
repo_info   :: struct { path: string, branch: string }
HTTPRequest :: struct { url: string }

Repo          :: struct { path: string }
My_Struct     :: struct { repo: myRepo, info: repo_info, site: Repo }
Http2_Request :: struct { request: HTTPRequest }

info :: proc(repo: myRepo) -> repo_info {
  return repo_info{ path: repo.path, branch: "main" }
}
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:3:1: error: struct "myRepo" is not Ada_Case
myRepo      :: struct { path: string }
^^^^^^
  hint: rename it to "My_Repo"
daemon.afkd:4:1: error: struct "repo_info" is not Ada_Case
repo_info   :: struct { path: string, branch: string }
^^^^^^^^^
  hint: rename it to "Repo_Info"
daemon.afkd:5:1: error: struct "HTTPRequest" is not Ada_Case
HTTPRequest :: struct { url: string }
^^^^^^^^^^^
  hint: rename it to "Http_Request"
"##,
    );
}

#[test]
fn constants_are_upper_snake() {
    // A struct-literal constant and a templated one are constants too. A reserved word
    // is the resolver's error alone.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"package main

sites     :: { blog: "/srv/blog", "web-ui": "/srv/ui" }
gitWrites :: [ "Bash(git push *)" ]
Site      :: struct { dir: string }
afkd_repo :: Site{ dir: "/srv/日本/afkd" }
for name, dir in sites {
  ports[name] :: "#{dir}:8000"
}

REPO       :: "/srv/afkd"
GIT_WRITES :: [ "Bash(git push *)", "Bash(git reset *)" ]
TRIES      :: 3
SHA256SUM  :: "e3b0c44298fc1c149afbf4c8996fb924"
env        :: 1
"##,
    )]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:3:1: error: constant "sites" is not UPPER_SNAKE
sites     :: { blog: "/srv/blog", "web-ui": "/srv/ui" }
^^^^^
  hint: rename it to "SITES"
daemon.afkd:4:1: error: constant "gitWrites" is not UPPER_SNAKE
gitWrites :: [ "Bash(git push *)" ]
^^^^^^^^^
  hint: rename it to "GIT_WRITES"
daemon.afkd:6:1: error: constant "afkd_repo" is not UPPER_SNAKE
afkd_repo :: Site{ dir: "/srv/日本/afkd" }
^^^^^^^^^
  hint: rename it to "AFKD_REPO"
daemon.afkd:8:3: error: constant "ports" is not UPPER_SNAKE
  ports[name] :: "#{dir}:8000"
  ^^^^^
  hint: rename it to "PORTS"
daemon.afkd:15:1: error: "env" is a reserved word and cannot be a name
env        :: 1
^^^
  hint: pick another name
"##,
    );
}

#[test]
fn everything_else_is_lower_snake() {
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r##"package main
import "Tools"
import "@test/kanban"
import "@acme/kanban" as acmeKanban

DoThing :: proc(phaseName: string) {
  Verdict := "#{phaseName} #{Tools.LIMIT}"
  for Item in [ "a", "b" ] {
    $ echo #{Item} #{Verdict}
  }
  parallel for Job in [ 1, 2 ] {
    $ echo #{Job}
  }
  for _, v in { k: 1 } {
    $ echo #{v}
  }
}

Builder     :: agent(claude) { }
repoJail    :: sandbox { }
HEAVY       :: queue
nightlyDocs :: service(manual) {
  on_run(Run) {
    DoThing("nightly")
  }
}
review :: service(acmeKanban.card) {
  on_run(_, card) { }
}

SITES :: { blog: 1 }
for siteName, _ in SITES {
  Hooks[siteName] :: queue
}

Branch :: struct { branchName: string }
"##,
        ),
        ("tools/tools.afkd", "package Tools\n\nLIMIT :: 3\n"),
    ]);
    let installed = [
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@acme/kanban"),
    ];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r##"daemon.afkd:4:26: error: plugin name "acmeKanban" is not lower_snake
import "@acme/kanban" as acmeKanban
                         ^^^^^^^^^^
  hint: rename it to "acme_kanban"
daemon.afkd:6:1: error: proc "DoThing" is not lower_snake
DoThing :: proc(phaseName: string) {
^^^^^^^
  hint: rename it to "do_thing"
daemon.afkd:6:17: error: parameter "phaseName" is not lower_snake
DoThing :: proc(phaseName: string) {
                ^^^^^^^^^
  hint: rename it to "phase_name"
daemon.afkd:7:3: error: local "Verdict" is not lower_snake
  Verdict := "#{phaseName} #{Tools.LIMIT}"
  ^^^^^^^
  hint: rename it to "verdict"
daemon.afkd:8:7: error: loop variable "Item" is not lower_snake
  for Item in [ "a", "b" ] {
      ^^^^
  hint: rename it to "item"
daemon.afkd:11:16: error: loop variable "Job" is not lower_snake
  parallel for Job in [ 1, 2 ] {
               ^^^
  hint: rename it to "job"
daemon.afkd:19:1: error: agent "Builder" is not lower_snake
Builder     :: agent(claude) { }
^^^^^^^
  hint: rename it to "builder"
daemon.afkd:20:1: error: sandbox "repoJail" is not lower_snake
repoJail    :: sandbox { }
^^^^^^^^
  hint: rename it to "repo_jail"
daemon.afkd:21:1: error: queue "HEAVY" is not lower_snake
HEAVY       :: queue
^^^^^
  hint: rename it to "heavy"
daemon.afkd:22:1: error: service "nightlyDocs" is not lower_snake
nightlyDocs :: service(manual) {
^^^^^^^^^^^
  hint: rename it to "nightly_docs"
daemon.afkd:23:10: error: parameter "Run" is not lower_snake
  on_run(Run) {
         ^^^
  hint: rename it to "run"
daemon.afkd:32:5: error: loop variable "siteName" is not lower_snake
for siteName, _ in SITES {
    ^^^^^^^^
  hint: rename it to "site_name"
daemon.afkd:33:3: error: queue "Hooks" is not lower_snake
  Hooks[siteName] :: queue
  ^^^^^
  hint: rename it to "hooks"
daemon.afkd:36:20: error: field "branchName" is not lower_snake
Branch :: struct { branchName: string }
                   ^^^^^^^^^^
  hint: rename it to "branch_name"
tools/tools.afkd:1:9: error: package "Tools" is not lower_snake
package Tools
        ^^^^^
  hint: rename it to "tools"
"##,
    );
}

#[test]
fn data_and_vocabulary_are_not_checked() {
    // Map keys and the index values they become, enum words, kinds, a plugin's handle
    // types, named arguments and struct literal fields are data or someone else's
    // vocabulary.
    let dir = config_dir(&[(
        "daemon.afkd",
        &r##"package main
import "@test/kanban"

KEYS :: { myKey: "/srv/a", "Web-UI": "/srv/ui", Blog: "/srv/blog" }
for key, dir in KEYS {
  hooks[key] :: service(manual) {
    work_dir dir
    on_run() {
      $ make deploy
    }
  }
}
Repo :: struct { path: string }
FIRST :: Repo{ path: KEYS.myKey }

b :: agent(claude) {
  effort          high
  permission_mode accept_edits
}

cards :: service(kanban) {
  BOARD
  on_run(run, card: kanban.Card) {
    kanban.move_to(card, "Review", at=top)
    daemon.run(hooks.Blog)
    daemon.run(hooks["Web-UI"])
  }
}
"##
        .replace("BOARD", BOARD),
    )]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(dir.path(), &installed, &[], "");
}

#[test]
fn the_hint_spells_the_name_in_its_case() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"package main

MyStruct  :: struct { path: string }
repo_info :: struct { path: string }
sites     :: [ "blog" ]

deploy :: proc(myRepo: MyStruct) {
  _1 := myRepo.path
  $ echo #{_1}
}
"##,
    )]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:3:1: error: struct "MyStruct" is not Ada_Case
MyStruct  :: struct { path: string }
^^^^^^^^
  hint: rename it to "My_Struct"
daemon.afkd:4:1: error: struct "repo_info" is not Ada_Case
repo_info :: struct { path: string }
^^^^^^^^^
  hint: rename it to "Repo_Info"
daemon.afkd:5:1: error: constant "sites" is not UPPER_SNAKE
sites     :: [ "blog" ]
^^^^^
  hint: rename it to "SITES"
daemon.afkd:7:16: error: parameter "myRepo" is not lower_snake
deploy :: proc(myRepo: MyStruct) {
               ^^^^^^
  hint: rename it to "my_repo"
daemon.afkd:8:3: error: local "_1" is not lower_snake
  _1 := myRepo.path
  ^^
  hint: start it with a letter
"##,
    );
}

#[test]
fn the_specs_example_is_what_a_load_reports() {
    // §2.4's example, from a file whose line 5 declares `sites`.
    let spec = include_str!("../../../docs/lang-v2.md");
    let section = spec
        .split_once("### 2.4 Identifiers and case")
        .expect("lang-v2.md has a §2.4")
        .1;
    let example = section
        .split_once("```\n")
        .and_then(|(_, block)| block.split_once("```"))
        .expect("§2.4 has an example")
        .0;
    let dir = config_dir(&[(
        "daemon.afkd",
        "package main\n\nREPO :: \"/srv/afkd\"\n\nsites :: { blog: \"/srv/blog\" }\n",
    )]);
    assert_check(dir.path(), &[], &[], example);
}

/// Every `.afkd` file under `dir` whose first line of code is a `package` line,
/// skipping build output, dependencies and hidden directories.
fn v2_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().unwrap().to_string_lossy();
        if path.is_dir() {
            if !(name.starts_with('.') || name == "target" || name == "node_modules") {
                v2_files(&path, out);
            }
        } else if name.ends_with(".afkd") {
            let text = fs::read_to_string(&path).unwrap();
            let first = text.lines().map(str::trim).find(|line| {
                !(line.is_empty() || line.starts_with("//") || line.starts_with("#!"))
            });
            if first.is_some_and(|line| line.starts_with("package")) {
                out.push(path);
            }
        }
    }
}

#[test]
fn every_v2_file_in_the_repo_is_named_by_the_rules() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    v2_files(&root, &mut files);
    let found: Vec<String> = files
        .iter()
        .map(|path| {
            let rel = path.strip_prefix(&root).unwrap();
            rel.to_string_lossy().replace('\\', "/")
        })
        .collect();
    for expected in [
        "crates/app/assets/default-config.afkd",
        "crates/lang/tests/fixtures/selfdev/selfdev/selfdev.afkd",
        "crates/cli/tests/fixtures/v2/tools/tools.afkd",
    ] {
        assert!(
            found.iter().any(|f| f == expected),
            "{expected} not in {found:?}"
        );
    }
    let mut report = String::new();
    for (path, rel) in files.iter().zip(&found) {
        let source = SourceFile::new(rel, fs::read_to_string(path).unwrap());
        let parsed = parse(source.text());
        for diagnostic in naming::check(&parsed.file) {
            report.push_str(&diagnostic.render(&source));
        }
    }
    assert!(report.is_empty(), "{report}");
}
