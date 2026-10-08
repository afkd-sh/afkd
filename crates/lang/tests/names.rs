//! Name resolution over real config trees (lang-v2 §2.4, §2.5, §3.5, §7.2, §7.3,
//! §16.1, §16.2): every §18.2 "Names" check and the per-file plugin rules, each as the
//! full §18.1 text a user reads, the loader's diagnostics first.

mod support;

use std::path::Path;

use afkd_lang::{resolve, ImportedPlugin, PluginShape};
use support::{assert_check, assert_typecheck, config_dir, env_of, load_dir, provider, with_env};

/// The main file of a tree whose package `apps` holds the files under test.
const MAIN: (&str, &str) = ("daemon.afkd", "\nimport \"apps\"\n");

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
    // `at=.top`), slot parameters, `shared.develop`, plugin members, `for _` and `env.get(…)` reads
    // in constants, settings and interpolations.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/selfdev");
    let installed = [provider(&root, "@test/kanban")];
    assert_check(&root, &installed, &SELFDEV_ENV, "");

    let program = load_dir(&root, &installed);
    let env = env_of(&SELFDEV_ENV);
    let resolved = resolve(&program, &with_env(&installed, &env));
    let identity = |pkg: &str, name: &str| resolved.packages[pkg].names[name].identity.clone();
    assert_eq!(identity("selfdev", "builder"), "selfdev.builder");
    assert_eq!(identity("shared", "develop"), "shared.develop");
    let selfdev = program.packages["selfdev"].files[0].id;
    let scope = &resolved.files[&selfdev];
    assert_eq!(scope.packages.keys().collect::<Vec<_>>(), ["shared"]);
    assert_eq!(
        scope.plugins["kanban"],
        ImportedPlugin {
            install: "@test/kanban".into(),
            shape: Some(PluginShape::Provider),
        }
    );

    // Without GH_TOKEN in the daemon's environment, its read falls back: a variable is
    // never required at load.
    assert_check(&root, &installed, &SELFDEV_ENV[..3], "");
}

#[test]
fn undefined_names_suggest_the_nearest() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/agents.afkd",
            "import \"vendor:claude\"\n\nbuilder :: agent(claude) { model \"opus\" }\nREPO    :: \"/srv/afkd\"\n",
        ),
        (
            "apps/procs.afkd",
            r#"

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
        r#"apps/procs.afkd:5:3: error: unknown name "buidler"
  buidler <- "go"
  ^^^^^^^
  hint: did you mean "builder" (apps/agents.afkd:3)?
apps/procs.afkd:6:12: error: unknown name "phse"
  $ echo #{phse} #{verdcit}
           ^^^^
  hint: did you mean "phase" (apps/procs.afkd:3)?
apps/procs.afkd:6:20: error: unknown name "verdcit"
  $ echo #{phse} #{verdcit}
                   ^^^^^^^
  hint: did you mean "verdict" (apps/procs.afkd:4)?
apps/procs.afkd:7:11: error: unknown name "repo"
  path := repo
          ^^^^
  hint: did you mean "REPO" (apps/agents.afkd:4)?
apps/procs.afkd:8:12: error: unknown name "xyzzy"
  other := xyzzy
           ^^^^^
apps/procs.afkd:10:14: error: unknown name "nope"
    日本語の説明 #{nope}
                   ^^^^
"#,
    );
}

#[test]
fn an_unknown_name_suggests_from_everything_visible() {
    // One case-only slip and one two-edit typo per source: a local, the package's top
    // level, an imported package, an imported plugin, std, the prelude, and an installed
    // plugin the file does not import, which the hint says to import.
    let dir = config_dir(&[
        MAIN,
        ("shared/queues.afkd", "\ndevelop :: queue\n"),
        (
            "apps/agents.afkd",
            "import \"vendor:claude\"\n\nbuilder :: agent(claude) { model \"opus\" }\n",
        ),
        (
            "apps/procs.afkd",
            r#"
import "shared"
import "@test/kanban"

check_all :: proc() {
  verdict := "pending"
  $ echo #{Verdict} #{vredict}
  $ echo #{Builder} #{buidler}
  $ echo #{SHARED} #{sahred}
  $ echo #{Kanban} #{kanbna}
  $ echo #{Git} #{gti}
  $ echo #{LEN} #{lenn}
  $ echo #{Plain} #{palin}
}
"#,
        ),
    ]);
    let installed = [
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@test/plain"),
    ];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r##"apps/procs.afkd:7:12: error: unknown name "Verdict"
  $ echo #{Verdict} #{vredict}
           ^^^^^^^
  hint: did you mean "verdict" (apps/procs.afkd:6)?
apps/procs.afkd:7:23: error: unknown name "vredict"
  $ echo #{Verdict} #{vredict}
                      ^^^^^^^
  hint: did you mean "verdict" (apps/procs.afkd:6)?
apps/procs.afkd:8:12: error: unknown name "Builder"
  $ echo #{Builder} #{buidler}
           ^^^^^^^
  hint: did you mean "builder" (apps/agents.afkd:3)?
apps/procs.afkd:8:23: error: unknown name "buidler"
  $ echo #{Builder} #{buidler}
                      ^^^^^^^
  hint: did you mean "builder" (apps/agents.afkd:3)?
apps/procs.afkd:9:12: error: unknown name "SHARED"
  $ echo #{SHARED} #{sahred}
           ^^^^^^
  hint: did you mean "shared"?
apps/procs.afkd:9:22: error: unknown name "sahred"
  $ echo #{SHARED} #{sahred}
                     ^^^^^^
  hint: did you mean "shared"?
apps/procs.afkd:10:12: error: unknown name "Kanban"
  $ echo #{Kanban} #{kanbna}
           ^^^^^^
  hint: did you mean "kanban"?
apps/procs.afkd:10:22: error: unknown name "kanbna"
  $ echo #{Kanban} #{kanbna}
                     ^^^^^^
  hint: did you mean "kanban"?
apps/procs.afkd:11:12: error: unknown name "Git"
  $ echo #{Git} #{gti}
           ^^^
  hint: did you mean "git"?
apps/procs.afkd:11:19: error: unknown name "gti"
  $ echo #{Git} #{gti}
                  ^^^
  hint: did you mean "git"?
apps/procs.afkd:12:12: error: unknown name "LEN"
  $ echo #{LEN} #{lenn}
           ^^^
  hint: did you mean "len"?
apps/procs.afkd:12:19: error: unknown name "lenn"
  $ echo #{LEN} #{lenn}
                  ^^^^
  hint: did you mean "len"?
apps/procs.afkd:13:12: error: unknown name "Plain"
  $ echo #{Plain} #{palin}
           ^^^^^
  hint: did you mean "plain"? add import "@test/plain"
apps/procs.afkd:13:21: error: unknown name "palin"
  $ echo #{Plain} #{palin}
                    ^^^^^
  hint: did you mean "plain"? add import "@test/plain"
"##,
    );
}

#[test]
fn import_clashes_point_at_the_name_as_bound() {
    // With `as`, the caret is on the alias, the name the file binds; without, on the path.
    // A package import's clash, like any other's, is fixed by renaming either side.
    let dir = config_dir(&[
        MAIN,
        ("shared/queues.afkd", "\n"),
        ("tools/tools.afkd", "\n"),
        (
            "apps/aliased.afkd",
            r#"
import "shared" as relay

relay :: queue
"#,
        ),
        (
            "apps/both.afkd",
            r#"
import "shared" as util
import "tools" as util
"#,
        ),
        (
            "apps/aliases.afkd",
            r#"
import "@test/kanban" as board
import "@acme/kanban" as board

board :: queue
"#,
        ),
        (
            "apps/package.afkd",
            r#"
import "shared"

shared :: queue
REPOS :: { blog: 1, api: 2 }

gate :: proc() {
  for key, key in REPOS {
  }
}
"#,
        ),
    ]);
    let installed = [
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@acme/kanban"),
    ];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r##"apps/aliased.afkd:2:20: error: "relay" is both a top-level name of package apps and a name imported in this file
import "shared" as relay
                   ^^^^^
  note: the declaration is here (apps/aliased.afkd:4)
  hint: rename the declaration, or import the package under another name: import "shared" as shared_pkg
apps/aliases.afkd:2:26: error: "board" is both a top-level name of package apps and a name imported in this file
import "@test/kanban" as board
                         ^^^^^
  note: the declaration is here (apps/aliases.afkd:5)
  hint: rename the declaration, or import the plugin under another name: import "@test/kanban" as test_kanban
apps/aliases.afkd:3:26: error: two plugins imported in this file are both named board
import "@acme/kanban" as board
                         ^^^^^
  note: the first is here (apps/aliases.afkd:2)
  hint: rename all but one with as, as in import "@acme/kanban" as acme_kanban
apps/both.afkd:3:19: error: two packages imported in this file are both named util
import "tools" as util
                  ^^^^
  note: the first is here (apps/both.afkd:2)
  hint: import one of them under another name: import "tools" as tools_pkg or import "shared" as shared_pkg
apps/package.afkd:2:8: error: "shared" is both a top-level name of package apps and a name imported in this file
import "shared"
       ^^^^^^^^
  note: the declaration is here (apps/package.afkd:4)
  hint: rename the declaration, or import the package under another name: import "shared" as shared_pkg
apps/package.afkd:8:12: error: "key" is already declared
  for key, key in REPOS {
           ^^^
  note: the first is here (apps/package.afkd:8)
  hint: rename one
"##,
    );
}

#[test]
fn unknown_members_of_packages() {
    let dir = config_dir(&[
        MAIN,
        (
            "shared/queues.afkd",
            "\ndevelop :: queue\nREPOS :: { blog: \"/srv/日本 blog\" }\n",
        ),
        (
            "apps/hooks.afkd",
            r#"import "core"; import "core:schedule"
import "shared"

develop :: service(manual) {
  queue shared.develp
  on_run(run: core.Run) {
    $ echo #{shared.REPOS.blog} #{shared.REPO}
  }
}
"#,
        ),
    ]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r#"apps/hooks.afkd:5:16: error: package shared has no name "develp"
  queue shared.develp
               ^^^^^^
  hint: did you mean "develop" (shared/queues.afkd:2)?
apps/hooks.afkd:7:42: error: package shared has no name "REPO"
    $ echo #{shared.REPOS.blog} #{shared.REPO}
                                         ^^^^
  hint: did you mean "REPOS" (shared/queues.afkd:3)?
"#,
    );
}

#[test]
fn a_package_path_binds_its_last_segment() {
    // `import "clients/acme"` binds `acme`. Of two paths with one name, the one that
    // loaded binds it; one the loader refused binds nothing, and is not "imported twice".
    // `as` does not let the second load: the two identities would collide (§3.3).
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r#"import "clients/acme"
import "x/util"
import "a/util"
import "b/util" as b_util
import "clients/acme"

LIMIT :: acme.QUOTA + util.MAX
"#,
        ),
        (
            "other.afkd",
            "// 請求
QUOTA_TOO :: acme.QUOTA
",
        ),
        (
            "clients/acme/請求.afkd",
            "QUOTA :: 3
",
        ),
        (
            "a/util/u.afkd",
            "MAX :: 2
",
        ),
        (
            "b/util/u.afkd",
            "MAX :: 9
",
        ),
    ]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:2:8: error: no package directory "x/util" under the config root
import "x/util"
       ^^^^^^^^
  hint: create the directory, or import one the note lists
  note: the config root has no package directories
daemon.afkd:4:8: error: two packages named "util": a/util/ and b/util/
import "b/util" as b_util
       ^^^^^^^^
  note: a/util/ is loaded first (daemon.afkd:3)
  hint: identities are package.name, so no two loaded packages may share a name: rename one directory
daemon.afkd:5:8: error: package "clients/acme" is imported twice in this file
import "clients/acme"
       ^^^^^^^^^^^^^^
  note: the first is here (daemon.afkd:1)
  hint: delete this import
other.afkd:2:14: error: unknown name "acme"
QUOTA_TOO :: acme.QUOTA
             ^^^^
  hint: package acme is not imported in this file: add import "clients/acme"
"#,
    );
    let program = load_dir(dir.path(), &[]);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    let limit = &resolved.packages["main"].names["LIMIT"];
    assert_eq!(
        limit.value.as_ref().map(ToString::to_string),
        Some("5".into())
    );
}

#[test]
fn a_package_imported_with_as_binds_only_its_as_name() {
    // `as` renames a package import in its file only: there `acme` names nothing, and a
    // sibling file importing it without `as` reaches it as `acme`. The identity stays
    // `acme.QUOTA` (§3.6), its types and enum members read through the `as` name, and a
    // renamed import that failed reports nothing more.
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r#"import "clients/acme" as acme_client
import "missing" as gone

LIMIT :: acme_client.QUOTA + 1
OTHER :: acme.QUOTA
GONE  :: gone.Y

charge :: proc(tier: acme_client.Tier) -> acme_client.Invoice {
  return acme_client.Invoice{ amount: LIMIT, note: "請求 — #{tier}" }
}

bill :: proc() -> acme_client.Invoice {
  tier := .gold
  $ echo #{acme.QUOTA}
  return charge(tier)
}
"#,
        ),
        (
            "other.afkd",
            "import \"clients/acme\"\n\nQUOTA_TOO :: acme.QUOTA\n",
        ),
        (
            "clients/acme/請求.afkd",
            r#"QUOTA :: 3

Tier :: enum { silver, gold }

Invoice :: struct { amount: int, note: string }
"#,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:2:8: error: no package directory "missing" under the config root
import "missing" as gone
       ^^^^^^^^^
  hint: create the directory, or import one the note lists
  note: the config root has no package directories
daemon.afkd:5:10: error: unknown name "acme"
OTHER :: acme.QUOTA
         ^^^^
  hint: this file imports "clients/acme" as acme_client: write acme_client.QUOTA
daemon.afkd:14:12: error: unknown name "acme"
  $ echo #{acme.QUOTA}
           ^^^^
  hint: this file imports "clients/acme" as acme_client: write acme_client.QUOTA
daemon.afkd:13:11: error: cannot tell which enum .gold belongs to
  tier := .gold
          ^^^^^
  hint: write it in full: acme_client.Tier.gold
"##,
    );
    let program = load_dir(dir.path(), &[]);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    let value = |name: &str| {
        let declared = &resolved.packages["main"].names[name];
        declared.value.as_ref().map(ToString::to_string)
    };
    assert_eq!(value("LIMIT"), Some("4".into()));
    assert_eq!(value("QUOTA_TOO"), Some("3".into()));
    assert_eq!(
        resolved.packages["acme"].names["QUOTA"].identity,
        "acme.QUOTA"
    );
    let main = &program.packages["main"].files;
    let scope = |path: &str| {
        let file = main.iter().find(|f| f.path.ends_with(path)).unwrap();
        resolved.files[&file.id].packages.clone()
    };
    assert_eq!(
        scope("daemon.afkd").into_iter().collect::<Vec<_>>(),
        [
            ("acme_client".to_string(), "acme".to_string()),
            ("gone".to_string(), "missing".to_string()),
        ]
    );
    assert_eq!(
        scope("other.afkd").into_iter().collect::<Vec<_>>(),
        [("acme".to_string(), "acme".to_string())]
    );
}

#[test]
fn a_plugin_imported_with_as_needs_no_clash() {
    // `as` on a plugin import is a rename, clash or not: `board` names the plugin in its
    // kind, its handle type and its actions, and its leaf names nothing in that file.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/develop.afkd",
            r#"import "core"
import "@test/kanban" as board

develop :: service(board) {
  board     "https://kanban.example/b/1"
  api_key   "k"
  token     "t"
  pick_from "Up for Grabs — 募集中"
  on_run(run: core.Run, card: board.Card) {
    _ = board.move_to(card, "Review — レビュー", at=.top)
  }
}

review :: service(kanban) {
  on_run(run: core.Run, card: board.Card) {
    _ = kanban.move_to(card, "Done", at=.bottom)
  }
}
"#,
        ),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"apps/develop.afkd:14:19: error: unknown service kind "kanban"
review :: service(kanban) {
                  ^^^^^^
  hint: this file imports "@test/kanban" as board: write service(board)
apps/develop.afkd:16:9: error: unknown name "kanban"
    _ = kanban.move_to(card, "Done", at=.bottom)
        ^^^^^^
  hint: this file imports "@test/kanban" as board: write board.move_to
"##,
    );
    let program = load_dir(dir.path(), &installed);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&installed, &env));
    let file = program.packages["apps"].files[0].id;
    assert_eq!(
        resolved.files[&file].plugins.keys().collect::<Vec<_>>(),
        ["board"]
    );
    assert_eq!(
        resolved.files[&file].plugins["board"].install,
        "@test/kanban"
    );
}

#[test]
fn two_renamed_plugins_sharing_a_leaf_hint_the_earlier_import() {
    // Both kanban plugins are imported under other names, so a read of `kanban` could
    // hint either: it names the earlier import, whatever order the file's names are kept
    // in. Resolved a few times over, so a hint that followed that order would differ.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/develop.afkd",
            r#"import "core"
import "@test/kanban" as board
import "@acme/kanban" as acme_board

DONE :: kanban.done_list

review :: service(kanban) {
  on_run(run: core.Run, card: board.Card) {
    _ = kanban.move_to(card, "Done — 完了", at=.bottom)
  }
}
"#,
        ),
    ]);
    let installed = [
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@acme/kanban"),
    ];
    for _ in 0..8 {
        assert_typecheck(
            dir.path(),
            &installed,
            &[],
            r##"apps/develop.afkd:5:9: error: unknown name "kanban"
DONE :: kanban.done_list
        ^^^^^^
  hint: this file imports "@test/kanban" as board: write board.done_list
apps/develop.afkd:7:19: error: unknown service kind "kanban"
review :: service(kanban) {
                  ^^^^^^
  hint: this file imports "@test/kanban" as board: write service(board)
apps/develop.afkd:9:9: error: unknown name "kanban"
    _ = kanban.move_to(card, "Done — 完了", at=.bottom)
        ^^^^^^
  hint: this file imports "@test/kanban" as board: write board.move_to
"##,
        );
    }
}

#[test]
fn an_as_equal_to_the_default_name_warns_once_at_the_as_name() {
    // An `as` that names the import's default renames nothing: one warning each, at the
    // `as` name, and the import binds as it would without it.
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r#"import "shared" as shared
import "@test/kanban" as kanban
import "core:fs" as fs

LIMIT :: shared.QUOTA

tidy :: proc(card: kanban.Card) {
  _ = fs.make_dir("/srv/キャッシュ/#{card.id}")
}
"#,
        ),
        ("shared/q.afkd", "QUOTA :: 3\n"),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"daemon.afkd:1:20: warning: "as shared" renames nothing: the import binds shared without it
import "shared" as shared
                   ^^^^^^
  hint: drop `as shared`
daemon.afkd:2:26: warning: "as kanban" renames nothing: the import binds kanban without it
import "@test/kanban" as kanban
                         ^^^^^^
  hint: drop `as kanban`
daemon.afkd:3:21: warning: "as fs" renames nothing: the import binds fs without it
import "core:fs" as fs
                    ^^
  hint: drop `as fs`
"##,
    );
    let program = load_dir(dir.path(), &installed);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&installed, &env));
    assert!(!resolved.has_errors());
    assert_eq!(
        resolved.packages["main"].names["LIMIT"]
            .value
            .as_ref()
            .map(ToString::to_string),
        Some("3".into())
    );
}

#[test]
fn a_plugin_or_package_not_imported_in_this_file() {
    // Two files of one package: only the first imports the plugin and `shared`.
    let dir = config_dir(&[
        MAIN,
        ("shared/queues.afkd", "\ndevelop :: queue\n"),
        (
            "apps/a.afkd",
            r#"import "core"
import "shared"
import "@test/kanban"

develop :: service(kanban) {
  queue shared.develop
  on_claim(card: kanban.Card) { kanban.move_to("In Progress", at=.top) }
}
"#,
        ),
        (
            "apps/b.afkd",
            r#"import "core"

discuss :: service(kanban) {
  queue shared.develop
  on_run(run: core.Run, card: kanban.Card) { kanban.comment("hi") }
}
reviewer :: agent(kanban.fast) { }
"#,
        ),
        ("apps/c.afkd", "\n\ntriage :: service(acme) { }\n"),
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
        r#"apps/b.afkd:3:20: error: unknown service kind "kanban"
discuss :: service(kanban) {
                   ^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@test/kanban" or import "@acme/kanban"
apps/b.afkd:4:9: error: unknown name "shared"
  queue shared.develop
        ^^^^^^
  hint: package shared is not imported in this file: add import "shared"
apps/b.afkd:5:31: error: unknown type "kanban.Card"
  on_run(run: core.Run, card: kanban.Card) { kanban.comment("hi") }
                              ^^^^^^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@test/kanban" or import "@acme/kanban"
apps/b.afkd:5:46: error: unknown name "kanban"
  on_run(run: core.Run, card: kanban.Card) { kanban.comment("hi") }
                                             ^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@test/kanban" or import "@acme/kanban"
apps/b.afkd:7:19: error: unknown agent kind "kanban.fast"
reviewer :: agent(kanban.fast) { }
                  ^^^^^^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@test/kanban" or import "@acme/kanban"
apps/c.afkd:3:19: error: unknown service kind "acme"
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
            "apps/a.afkd",
            "\nREPO :: \"/a\"\ndevelop :: queue\nhooks :: queue\n",
        ),
        (
            "apps/b.afkd",
            r#"
develop :: queue { capacity 2 }
repo    :: queue
hooks   :: queue
Hooks   :: struct { n: int }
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
        r#"apps/b.afkd:2:1: error: "develop" is declared twice in package apps
develop :: queue { capacity 2 }
^^^^^^^
  note: first declared here (apps/a.afkd:3)
  hint: rename one of them, or delete one
apps/b.afkd:3:1: error: "repo" and "REPO" differ only in case
repo    :: queue
^^^^
  note: "REPO" is declared here (apps/a.afkd:2)
  hint: names are case-sensitive but must not differ only in case; rename one
apps/b.afkd:4:1: error: "hooks" is declared twice in package apps
hooks   :: queue
^^^^^
  note: first declared here (apps/a.afkd:4)
  hint: rename one of them, or delete one
apps/b.afkd:5:1: error: "Hooks" and "hooks" differ only in case
Hooks   :: struct { n: int }
^^^^^
  note: "hooks" is declared here (apps/a.afkd:4)
  hint: names are case-sensitive but must not differ only in case; rename one
apps/b.afkd:6:29: error: parameter "phase" is declared twice
gate :: proc(phase: string, phase: string, Phase: string) {
                            ^^^^^
  note: the first is here (apps/b.afkd:6)
  hint: rename one
apps/b.afkd:6:44: error: parameter "Phase" is not lower_snake
gate :: proc(phase: string, phase: string, Phase: string) {
                                           ^^^^^
  hint: rename it to "phase"
apps/b.afkd:6:44: error: "Phase" and "phase" differ only in case
gate :: proc(phase: string, phase: string, Phase: string) {
                                           ^^^^^
  note: "phase" is declared here (apps/b.afkd:6)
  hint: names are case-sensitive but must not differ only in case; rename one
apps/b.afkd:8:3: error: "x" is already declared in this block
  x := 2
  ^
  note: the first is here (apps/b.afkd:7)
  hint: use `=` to reassign
apps/b.afkd:9:3: error: local "X" is not lower_snake
  X := 3
  ^
  hint: rename it to "x"
apps/b.afkd:9:3: error: "X" and "x" differ only in case
  X := 3
  ^
  note: "x" is declared here (apps/b.afkd:7)
  hint: names are case-sensitive but must not differ only in case; rename one
"#,
    );
}

#[test]
fn reserved_words_are_not_names() {
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r#"
import "float"
import "@test/kanban" as sh

queue :: 3
if :: 3
_ :: 4
delete_key :: 1
gate :: proc(len: int) {
  int := 1
  for sandbox, _ in { a: 1 } { }
  for run in [ 1 ] { }
  _ := 3
  x := _
  for _ in 0..<3 { }
}
fail :: proc() { }
notify :: proc(fail: string) { }
report :: proc() {
  fail := "失敗 ✗"
}
"#,
        ),
        ("float/files.afkd", "\n"),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"daemon.afkd:2:8: error: directory "float/" cannot be a package: "float" is a reserved word
import "float"
       ^^^^^^^
  hint: rename the directory
daemon.afkd:6:1: error: expected a declaration, found `if`
if :: 3
^^
  hint: `if` is a reserved word; pick another name
daemon.afkd:3:26: error: "sh" is a reserved word and cannot be a name
import "@test/kanban" as sh
                         ^^
  hint: pick another name
daemon.afkd:5:1: error: "queue" is a reserved word and cannot be a name
queue :: 3
^^^^^
  hint: pick another name
daemon.afkd:7:1: error: "_" discards a value and declares nothing
_ :: 4
^
  hint: give it a name
daemon.afkd:8:1: error: "delete_key" is a reserved word and cannot be a name
delete_key :: 1
^^^^^^^^^^
  hint: pick another name
daemon.afkd:9:14: error: "len" is a reserved word and cannot be a name
gate :: proc(len: int) {
             ^^^
  hint: pick another name
daemon.afkd:10:3: error: "int" is a reserved word and cannot be a name
  int := 1
  ^^^
  hint: pick another name
daemon.afkd:11:7: error: "sandbox" is a reserved word and cannot be a name
  for sandbox, _ in { a: 1 } { }
      ^^^^^^^
  hint: pick another name
daemon.afkd:13:3: error: "_" discards a value and declares nothing
  _ := 3
  ^
  hint: drop the value with `_ = …`, or give it a name
daemon.afkd:14:8: error: "_" cannot be read
  x := _
       ^
  hint: give the value a name to read it
daemon.afkd:17:1: error: "fail" is a reserved word and cannot be a name
fail :: proc() { }
^^^^
  hint: pick another name
daemon.afkd:18:16: error: "fail" is a reserved word and cannot be a name
notify :: proc(fail: string) { }
               ^^^^
  hint: pick another name
daemon.afkd:20:3: error: "fail" is a reserved word and cannot be a name
  fail := "失敗 ✗"
  ^^^^
  hint: pick another name
"#,
    );
}

#[test]
fn membership_calls_are_reserved() {
    // `has_key` and `contains` are prelude functions (§6.7), so no declaration,
    // parameter or local takes either name.
    let dir = config_dir(&[(
        "daemon.afkd",
        r#"
has_key :: 1
check :: proc(contains: list[string]) {
  has_key := "鍵 ✓"
}
"#,
    )]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:2:1: error: "has_key" is a reserved word and cannot be a name
has_key :: 1
^^^^^^^
  hint: pick another name
daemon.afkd:3:15: error: "contains" is a reserved word and cannot be a name
check :: proc(contains: list[string]) {
              ^^^^^^^^
  hint: pick another name
daemon.afkd:4:3: error: "has_key" is a reserved word and cannot be a name
  has_key := "鍵 ✓"
  ^^^^^^^
  hint: pick another name
"##,
    );
}

#[test]
fn no_shadowing() {
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r#"
import "shared"
import "@test/kanban"

REPO :: "/srv"
deploy :: proc(target: string) {
  for repo in [ "blog" ] {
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
        ("shared/queues.afkd", "\n"),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"daemon.afkd:8:5: error: "target" is already declared
    target := "x"
    ^^^^^^
  note: the parameter target is here (daemon.afkd:6)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
daemon.afkd:11:7: error: "step" is already declared
      step := 2
      ^^^^
  note: the local step is here (daemon.afkd:9)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
daemon.afkd:13:5: error: local "REPO" is not lower_snake
    REPO := 2
    ^^^^
  hint: rename it to "repo"
daemon.afkd:13:5: error: "REPO" is already declared
    REPO := 2
    ^^^^
  note: the top-level REPO is here (daemon.afkd:5)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
daemon.afkd:14:5: error: "repo" is already declared
    repo := 3
    ^^^^
  note: the loop variable repo is here (daemon.afkd:7)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
daemon.afkd:15:5: error: "shared" is already declared
    shared := 4
    ^^^^^^
  note: the imported package shared is here (daemon.afkd:2)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
daemon.afkd:16:5: error: "kanban" is already declared
    kanban := 5
    ^^^^^^
  note: the imported plugin kanban is here (daemon.afkd:3)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
daemon.afkd:17:14: error: unknown name "fresh"
    fresh := fresh
             ^^^^^
"#,
    );
}

#[test]
fn assignments_to_what_cannot_change() {
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r#"import "core:fs"; import "vendor:claude"
import "shared"
import "@test/kanban"

REPO  :: "/srv"
SITES :: { blog: "/srv/blog" }
GIT_WRITES :: [ "Bash(git push *)" ]
builder :: agent(claude) { }
gate :: proc() { }
deploy :: proc(target: string) {
  for repo in [ "blog" ] {
    REPO = "/x"
    SITES.blog = "/x"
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
        ("shared/consts.afkd", "\nX :: 1\n"),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"daemon.afkd:12:5: error: cannot assign to constant "REPO"
    REPO = "/x"
    ^^^^
  hint: constants are immutable; copy it into a local with :=
daemon.afkd:13:5: error: cannot assign to constant "SITES"
    SITES.blog = "/x"
    ^^^^^^^^^^
  hint: constants are immutable; copy it into a local with :=
daemon.afkd:14:5: error: cannot assign to constant "GIT_WRITES"
    GIT_WRITES += [ "Bash(git reset *)" ]
    ^^^^^^^^^^
  hint: constants are immutable; copy it into a local with :=
daemon.afkd:15:5: error: cannot assign to agent "builder"
    builder = 1
    ^^^^^^^
  hint: definitions are fixed at load
daemon.afkd:16:5: error: cannot assign to proc "gate"
    gate = 1
    ^^^^
  hint: definitions are fixed at load
daemon.afkd:17:5: error: cannot assign to loop variable "repo"
    repo = "x"
    ^^^^
  hint: copy it into a local with :=
daemon.afkd:18:22: error: cannot assign to loop variable "i"
    for i in [ 1 ] { i += 1 }
                     ^
  hint: copy it into a local with :=
daemon.afkd:19:5: error: cannot assign to proc "deploy"
    deploy = 1
    ^^^^^^
  hint: definitions are fixed at load
daemon.afkd:20:5: error: cannot assign to a name of package "shared"
    shared.X = 1
    ^^^^^^^^
  hint: declare a local with := and assign to that
daemon.afkd:21:5: error: cannot assign to a name of plugin "kanban"
    kanban.me = 1
    ^^^^^^^^^
  hint: declare a local with := and assign to that
daemon.afkd:22:5: error: cannot assign to a name of std namespace "fs"
    fs.root = 1
    ^^^^^^^
  hint: declare a local with := and assign to that
daemon.afkd:23:5: error: cannot assign to prelude function "sh"
    sh = 1
    ^^
  hint: declare a local with := and assign to that
daemon.afkd:28:8: error: unknown name "nope"
    xs[nope] = 3
       ^^^^
"#,
    );
}

#[test]
fn plugin_names_per_file() {
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r#"
import "apps"
import "shared"
import "@test/kanban" as k2
import "@test/shared"
import "@test/git"
import "@test/kanban"
import "shared"
"#,
        ),
        ("shared/queues.afkd", "\n"),
        (
            "apps/clash.afkd",
            r#"import "core"
import "@test/kanban"
import "@acme/kanban"

develop :: service(kanban) { on_run(run: core.Run, card: kanban.Card) { kanban.move_to("Review", at=.top) } }
"#,
        ),
        (
            "apps/renamed.afkd",
            r#"import "core"
import "@test/kanban"
import "@acme/kanban" as acme_kanban

review :: service(acme_kanban.pr) {
  on_run(run: core.Run, pr: acme_kanban.Pull_Request) {
    acme_kanban.comment("hi")
    kanban.comment("hi")
  }
}
"#,
        ),
        (
            "apps/other.afkd",
            "\nimport \"@test/other\"\n\nother :: queue\n",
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
        r#"daemon.afkd:5:8: error: plugin name "shared" is also a package imported in this file
import "@test/shared"
       ^^^^^^^^^^^^^^
  note: the package import is here (daemon.afkd:3)
  hint: import one of them under another name: import "@test/shared" as test_shared or import "shared" as shared_pkg
daemon.afkd:7:8: error: "@test/kanban" is imported twice in this file
import "@test/kanban"
       ^^^^^^^^^^^^^^
  note: the first is here (daemon.afkd:4)
  hint: delete this import
daemon.afkd:8:8: error: package "shared" is imported twice in this file
import "shared"
       ^^^^^^^^
  note: the first is here (daemon.afkd:3)
  hint: delete this import
apps/clash.afkd:3:8: error: two plugins imported in this file are both named kanban
import "@acme/kanban"
       ^^^^^^^^^^^^^^
  note: the first is here (apps/clash.afkd:2)
  hint: rename all but one with as, as in import "@acme/kanban" as acme_kanban
apps/other.afkd:2:8: error: "other" is both a top-level name of package apps and a name imported in this file
import "@test/other"
       ^^^^^^^^^^^^^
  note: the declaration is here (apps/other.afkd:4)
  hint: rename the declaration, or import the plugin under another name: import "@test/other" as test_other
"#,
    );

    // The legal clash binds each plugin under its own name.
    let program = load_dir(dir.path(), &installed);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&installed, &env));
    let renamed = program.packages["apps"]
        .files
        .iter()
        .find(|f| program.source(f.id).path() == "apps/renamed.afkd")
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
            "apps/kinds.afkd",
            r#"import "core"
import "@test/kanban"

a :: service(intervall) { }
b :: agent(clade) { }
c :: service(interval.x) { }
d :: service(kanban.pr) { }
e :: agent(kanban) { }
f :: proc(worker: kanban.Fast_Agent) { }
g :: service(zzzzzz) { }
"#,
        ),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"apps/kinds.afkd:4:14: error: unknown service kind "intervall"
a :: service(intervall) { }
             ^^^^^^^^^
  hint: did you mean "interval"?
apps/kinds.afkd:5:12: error: unknown agent kind "clade"
b :: agent(clade) { }
           ^^^^^
  hint: did you mean "claude"?
apps/kinds.afkd:6:14: error: unknown service kind "interval.x"
c :: service(interval.x) { }
             ^^^^^^^^^^
  hint: compiled-in service kinds are interval, daily, hourly, monthly, fswatch, webhook and manual; a plugin adds its kinds where it is imported
apps/kinds.afkd:10:14: error: unknown service kind "zzzzzz"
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
        "daemon.afkd",
        r#"
import "@test/kanban"; import "vendor:claude"

gate :: proc(level: string) { }
builder :: agent(claude) {
  effort hihg
  days   [ mon, tue, "wed" ]
  on_stop() {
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
        r#"daemon.afkd:10:10: error: unknown name "hihg"
    gate(hihg)
         ^^^^
daemon.afkd:11:14: error: unknown name "hihg"
    level := hihg
             ^^^^
daemon.afkd:12:16: error: unknown name "hihg"
    items := [ hihg ]
               ^^^^
daemon.afkd:14:15: error: unknown name "hihg"
  env { MODE: hihg }
              ^^^^
"#,
    );
}

#[test]
fn namespaces_are_not_values() {
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r#"import "core:fs"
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
        ("shared/queues.afkd", "\n"),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_check(
        dir.path(),
        &installed,
        &[],
        r#"daemon.afkd:6:8: error: package shared is not a value
  a := shared
       ^^^^^^
  hint: name one of its members, as in shared.<name>
daemon.afkd:7:8: error: plugin kanban is not a value
  b := kanban
       ^^^^^^
  hint: name one of its members, as in kanban.<name>
daemon.afkd:8:8: error: std namespace fs is not a value
  c := fs
       ^^
  hint: name one of its members, as in fs.<name>
daemon.afkd:9:8: error: package shared is not a value
  d := shared[1]
       ^^^^^^
  hint: name one of its members, as in shared.<name>
"#,
    );
}
