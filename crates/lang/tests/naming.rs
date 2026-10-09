//! Naming conventions (lang-v2 §2.4): `Ada_Case` types, `UPPER_SNAKE` constants and
//! `lower_snake` everything else declared, each misnamed declaration a golden of the full
//! §18.1 text with the corrected spelling as its hint, and a clean pass over every v2
//! file in the repo.

mod support;

use std::fs;
use std::path::Path;

use afkd_lang::{naming, parse, SourceFile};
use support::{assert_check, assert_typecheck, config_dir, provider, v2_files};

/// The kanban tracker's settings, which a `service(kanban)` needs.
const BOARD: &str =
    r#"board "https://kanban.example/b/1"; api_key "k"; token "t"; pick_from "Up for Grabs""#;

#[test]
fn types_are_ada_case() {
    // A misnamed struct still names its type, so its uses report nothing more.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"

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
    // A struct-literal constant and one read off another are constants too. A reserved
    // word is the resolver's error alone.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"

sites     :: { blog: "/srv/blog", "web-ui": "/srv/ui" }
gitWrites :: [ "Bash(git push *)" ]
Site      :: struct { dir: string }
afkd_repo :: Site{ dir: "/srv/日本/afkd" }
ports     :: "#{sites.blog}:8000"

REPO       :: "/srv/afkd"
GIT_WRITES :: [ "Bash(git push *)", "Bash(git reset *)" ]
TRIES      :: 3
SHA256SUM  :: "e3b0c44298fc1c149afbf4c8996fb924"
len        :: 1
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
daemon.afkd:7:1: error: constant "ports" is not UPPER_SNAKE
ports     :: "#{sites.blog}:8000"
^^^^^
  hint: rename it to "PORTS"
daemon.afkd:13:1: error: "len" is a reserved word and cannot be a name
len        :: 1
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
            r##"import "core"; import "core:manual"; import "vendor:claude"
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
  on_run(Run: core.Run) {
    DoThing("nightly")
  }
}
review :: service(acmeKanban.card) {
  on_run(_: core.Run, card: acmeKanban.Card) { }
}

Branch :: struct { branchName: string }
"##,
        ),
        ("Tools/tools.afkd", "LIMIT :: 3\n"),
    ]);
    let installed = [
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@acme/kanban"),
    ];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r##"daemon.afkd:2:8: error: directory "Tools/" cannot be a package: "Tools" is not a lower_snake name
import "Tools"
       ^^^^^^^
  hint: rename the directory to "tools"
daemon.afkd:4:26: error: plugin name "acmeKanban" is not lower_snake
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
  on_run(Run: core.Run) {
         ^^^
  hint: rename it to "run"
daemon.afkd:31:20: error: field "branchName" is not lower_snake
Branch :: struct { branchName: string }
                   ^^^^^^^^^^
  hint: rename it to "branch_name"
"##,
    );
}

#[test]
fn every_import_s_as_name_is_lower_snake_and_not_reserved() {
    // A package's `as` name is checked as a plugin's and a std package's are: in its
    // case, and never a reserved word.
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r##"import "shared" as SharedLib
import "@test/kanban" as Board
import "core:fs" as StdFs
import "apps"
"##,
        ),
        (
            "apps/reserved.afkd",
            r##"import "shared" as len
import "@test/kanban" as len
import "core:fs" as len
"##,
        ),
        ("shared/q.afkd", "QUOTA :: 3\n"),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r##"daemon.afkd:1:20: error: package name "SharedLib" is not lower_snake
import "shared" as SharedLib
                   ^^^^^^^^^
  hint: rename it to "shared_lib"
daemon.afkd:2:26: error: plugin name "Board" is not lower_snake
import "@test/kanban" as Board
                         ^^^^^
  hint: rename it to "board"
daemon.afkd:3:21: error: std package name "StdFs" is not lower_snake
import "core:fs" as StdFs
                    ^^^^^
  hint: rename it to "std_fs"
apps/reserved.afkd:1:20: error: "len" is a reserved word and cannot be a name
import "shared" as len
                   ^^^
  hint: pick another name
apps/reserved.afkd:2:26: error: "len" is a reserved word and cannot be a name
import "@test/kanban" as len
                         ^^^
  hint: pick another name
apps/reserved.afkd:3:21: error: "len" is a reserved word and cannot be a name
import "core:fs" as len
                    ^^^
  hint: pick another name
"##,
    );
}

#[test]
fn data_and_vocabulary_are_not_checked() {
    // Map keys, enum words, kinds, a plugin's handle types, named arguments and struct
    // literal fields are data or someone else's vocabulary.
    let dir = config_dir(&[(
        "daemon.afkd",
        &r##"import "core"; import "core:daemon"; import "core:manual"; import "vendor:claude"
import "@test/kanban"

KEYS :: { myKey: "/srv/a", "Web-UI": "/srv/ui", Blog: "/srv/blog" }
hooks :: service(manual) {
  work_dir KEYS["Web-UI"]
  on_run(run: core.Run) {
    $ make deploy #{KEYS["Blog"]}
  }
}
Repo :: struct { path: string }
FIRST :: Repo{ path: KEYS["myKey"] }

b :: agent(claude) {
  effort          high
  permission_mode accept_edits
}

cards :: service(kanban) {
  BOARD
  on_run(run: core.Run, card: kanban.Card) {
    _ = kanban.move_to(card, "Review", at=.top)
    _ = daemon.run(hooks)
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
        r##"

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
        "\n\nREPO :: \"/srv/afkd\"\n\nsites :: { blog: \"/srv/blog\" }\n",
    )]);
    assert_check(dir.path(), &[], &[], example);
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

#[test]
fn local_declarations_are_named_as_top_level_ones() {
    // Each kind a block may declare (§4.4), a local proc's parameters and its own local
    // definitions included; correctly named ones report nothing.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "vendor:claude"

review :: proc(diff: string) {
  maxTries :: 3
  repoInfo :: struct { Path: string }
  Phase :: enum { Draft, live }
  Critic :: agent(claude) { model "opus" }
  JAIL :: sandbox { network none }
  Helper :: proc(Text: string) {
    innerLimit :: 2
    $ echo #{Text}
  }
}

fine :: proc(diff: string) {
  MAX_TRIES :: 3
  Repo_Info :: struct { path: string }
  critic :: agent(claude) { model "opus — 日本" }
  helper :: proc(text: string) {
    $ echo #{text}
  }
  helper(diff)
  critic <- "review #{diff}, at most #{MAX_TRIES} times"
}
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:4:3: error: constant "maxTries" is not UPPER_SNAKE
  maxTries :: 3
  ^^^^^^^^
  hint: rename it to "MAX_TRIES"
daemon.afkd:5:3: error: struct "repoInfo" is not Ada_Case
  repoInfo :: struct { Path: string }
  ^^^^^^^^
  hint: rename it to "Repo_Info"
daemon.afkd:5:24: error: field "Path" is not lower_snake
  repoInfo :: struct { Path: string }
                       ^^^^
  hint: rename it to "path"
daemon.afkd:6:19: error: enum member "Draft" is not lower_snake
  Phase :: enum { Draft, live }
                  ^^^^^
  hint: rename it to "draft"
daemon.afkd:7:3: error: agent "Critic" is not lower_snake
  Critic :: agent(claude) { model "opus" }
  ^^^^^^
  hint: rename it to "critic"
daemon.afkd:8:3: error: sandbox "JAIL" is not lower_snake
  JAIL :: sandbox { network none }
  ^^^^
  hint: rename it to "jail"
daemon.afkd:9:3: error: proc "Helper" is not lower_snake
  Helper :: proc(Text: string) {
  ^^^^^^
  hint: rename it to "helper"
daemon.afkd:9:18: error: parameter "Text" is not lower_snake
  Helper :: proc(Text: string) {
                 ^^^^
  hint: rename it to "text"
daemon.afkd:10:5: error: constant "innerLimit" is not UPPER_SNAKE
    innerLimit :: 2
    ^^^^^^^^^^
  hint: rename it to "INNER_LIMIT"
daemon.afkd:23:3: warning: the claude.Reply that critic <- … returns is never used
  critic <- "review #{diff}, at most #{MAX_TRIES} times"
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := critic <- … then if !r.ok { fail(r.error) }, or drop it with _ = critic <- …
"##,
    );
}
