//! Name resolution over real config trees (reference §1.4, §1.6, §12.6, §4.3, §4.4,
//! §13.1, §13.2): what a name binds to, its identity, and each file's scope. The §16.3
//! "Names" checks and the per-file plugin rules are the conformance cases in
//! `tests/conformance/names/`.

use std::path::Path;

use afkd_lang::{resolve, ImportedPlugin, PluginShape, Severity};

use crate::support::{
    assert_check, assert_typecheck, config_dir, env_of, load_dir, provider, typecheck, with_env,
};

/// The main file of a tree whose package `apps` holds the files under test.
const MAIN: (&str, &str) = ("daemon.afk", "\nimport \"apps\"\n");

/// The environment §24's selfdev fixture reads.
const SELFDEV_ENV: [(&str, &str); 4] = [
    ("HOME", "/home/user"),
    ("KANBAN_API_KEY", "key"),
    ("KANBAN_TOKEN", "token"),
    ("GH_TOKEN", "ghp_x"),
];

#[test]
fn the_selfdev_fixture_resolves_clean() {
    // §24's tree: enum words (`effort High`, `network host`, `instances on({"*": n(1)})`,
    // `at=Top`), slot parameters, `shared.develop`, plugin members, `for _` and `env.get(…)` reads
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
fn two_package_paths_with_one_last_segment_both_load_and_bind_apart() {
    // `import "clients/acme"` binds `acme`. `a/util` and `b/util` both load: the file binds
    // `util` to `a/util` and `b_util` to `b/util`, so `util.MAX` is `a/util`'s. The errors
    // are `names/a_missing_path_binds_nothing_and_an_unimported_one_hints_its_path`'s.
    let dir = config_dir(&[
        (
            "daemon.afk",
            r#"import "clients/acme"
import "x/util"
import "a/util"
import "b/util" as b_util
import "clients/acme"

LIMIT :: acme.QUOTA + util.MAX
"#,
        ),
        ("clients/acme/請求.afk", "QUOTA :: 3\n"),
        ("a/util/u.afk", "MAX :: 2\n"),
        ("b/util/u.afk", "MAX :: 9\n"),
    ]);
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
    // `as` renames a package import in its file only, and a sibling file importing it
    // without `as` reaches it as `acme`. The identity stays `clients/acme.QUOTA` (§3.6). The
    // errors are `names/a_package_imported_with_as_binds_only_its_as_name`'s.
    let dir = config_dir(&[
        (
            "daemon.afk",
            r#"import "clients/acme" as acme_client
import "missing" as gone

LIMIT :: acme_client.QUOTA + 1
"#,
        ),
        (
            "other.afk",
            "import \"clients/acme\"\n\nQUOTA_TOO :: acme.QUOTA\n",
        ),
        ("clients/acme/請求.afk", "QUOTA :: 3\n"),
    ]);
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
        resolved.packages["clients/acme"].names["QUOTA"].identity,
        "clients/acme.QUOTA"
    );
    let main = &program.packages["main"].files;
    let scope = |path: &str| {
        let file = main.iter().find(|f| f.path.ends_with(path)).unwrap();
        resolved.files[&file.id].packages.clone()
    };
    assert_eq!(
        scope("daemon.afk").into_iter().collect::<Vec<_>>(),
        [
            ("acme_client".to_owned(), "clients/acme".to_owned()),
            ("gone".to_owned(), "missing".to_owned()),
        ]
    );
    assert_eq!(
        scope("other.afk").into_iter().collect::<Vec<_>>(),
        [("acme".to_owned(), "clients/acme".to_owned())]
    );
}

#[test]
fn a_plugin_imported_with_as_binds_only_its_as_name() {
    // `as` on a plugin import is a rename, clash or not: the file binds `board`, and its
    // leaf names nothing there. What a read of the leaf reports is
    // `names/a_plugin_imported_with_as_needs_no_clash`.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/develop.afk",
            "import \"afkd\"\nimport \"@test/kanban\" as board\n",
        ),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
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
fn two_renamed_plugins_sharing_a_leaf_hint_alike_every_time() {
    // Both kanban plugins are imported under other names, so a read of `kanban` could
    // hint either: it names the earlier import, whatever order the file's names are kept
    // in. Resolved a few times over, so a hint that followed that order would differ.
    // Which import it names is
    // `names/two_renamed_plugins_sharing_a_leaf_hint_the_earlier_import`.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/develop.afk",
            r#"import "afkd"
import "@test/kanban" as board
import "@acme/kanban" as acme_board

DONE :: kanban.done_list

review :: service(kanban) {
  on_run proc(run: afkd.Run, card: board.Card) {
    _ = kanban.move_to(card, "Done — 完了", at=Bottom)
  }
}
"#,
        ),
    ]);
    let installed = [
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@acme/kanban"),
    ];
    let first = typecheck(dir.path(), &installed, &[]);
    assert!(first.contains("hint: this file imports"), "{first}");
    for _ in 0..8 {
        assert_eq!(typecheck(dir.path(), &installed, &[]), first);
    }
}

#[test]
fn an_as_equal_to_the_default_name_binds_as_without_it() {
    // An `as` that names the import's default renames nothing, and the import binds as it
    // would without it. Its warnings are
    // `names/an_as_equal_to_the_default_name_warns_once_at_the_as_name`'s.
    let dir = config_dir(&[
        (
            "daemon.afk",
            "import \"shared\" as shared\n\nLIMIT :: shared.QUOTA\n",
        ),
        ("shared/q.afk", "QUOTA :: 3\n"),
    ]);
    let program = load_dir(dir.path(), &[]);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    assert!(resolved
        .diagnostics
        .iter()
        .all(|d| d.diagnostic.severity != Severity::Error));
    assert_eq!(
        resolved.packages["main"].names["LIMIT"]
            .value
            .as_ref()
            .map(ToString::to_string),
        Some("3".into())
    );
}

#[test]
fn two_plugins_of_one_leaf_bind_under_their_own_names() {
    // The legal clash binds each plugin under its own name. The per-file plugin errors
    // are `names/plugin_names_per_file`'s.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/renamed.afk",
            "import \"@test/kanban\"\nimport \"@acme/kanban\" as acme_kanban\n",
        ),
    ]);
    let installed = [
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@acme/kanban"),
    ];
    let program = load_dir(dir.path(), &installed);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&installed, &env));
    let renamed = program.packages["apps"].files[0].id;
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
fn test_is_reserved_as_a_name_and_free_as_a_member_or_a_key() {
    // `test` starts a test block only at the top level before a string (§2.5), so it is a
    // reserved word for every declared name, and still a member after a dot and a map key.
    let reserved = "\"test\" is a reserved word and cannot be a name";
    let declared: [(&str, &[(&str, &str)]); 5] = [
        ("a constant", &[("daemon.afk", "test :: 1\n")]),
        (
            "a local",
            &[(
                "daemon.afk",
                "check :: proc() -> int {\n  test := 2\n  return test\n}\n",
            )],
        ),
        (
            "a parameter",
            &[(
                "daemon.afk",
                "check :: proc(test: int) -> int {\n  return test\n}\n",
            )],
        ),
        (
            "an import name",
            &[(
                "daemon.afk",
                "import \"std:str\" as test\n\nSTR :: test.upper(\"日本\")\n",
            )],
        ),
        (
            "a package directory",
            &[
                ("daemon.afk", "import \"test\"\n"),
                ("test/t.afk", "X :: 1\n"),
            ],
        ),
    ];
    for (what, files) in declared {
        let dir = config_dir(files);
        let report = typecheck(dir.path(), &[], &[]);
        if what == "a package directory" {
            assert!(
                report.contains(
                    "directory \"test/\" cannot be a package: \"test\" is a reserved word"
                ),
                "{what}:\n{report}"
            );
        } else {
            assert!(report.contains(reserved), "{what}:\n{report}");
        }
    }

    let dir = config_dir(&[(
        "daemon.afk",
        "KEYS :: { test: 1 }\n\nRow :: struct { test: int }\n\nPAIR :: Row { test 2 }\n\nSUM :: (KEYS[\"test\"] ?? 0) + PAIR.test\n",
    )]);
    assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn std_test_binds_the_word_test_and_no_other_import_may() {
    // `std:test` is the one package bound by a reserved word, its own name (§14.28); another
    // package under `as test`, and `std:test` under another reserved word, stay refused.
    let dir = config_dir(&[(
        "daemon.afk",
        "import \"std:test\"\n\ngo :: proc() -> int {\n  return 1\n}\n",
    )]);
    assert_typecheck(dir.path(), &[], &[], "");

    let dir = config_dir(&[(
        "daemon.afk",
        "import \"std:test\" as check\n\ngo :: proc() -> int {\n  return 1\n}\n",
    )]);
    assert_typecheck(dir.path(), &[], &[], "");

    let dir = config_dir(&[(
        "daemon.afk",
        "import \"std:str\" as test\n\nSTR :: test.upper(\"日本\")\n",
    )]);
    let report = typecheck(dir.path(), &[], &[]);
    assert!(
        report.contains("\"test\" is a reserved word and cannot be a name"),
        "{report}"
    );

    let dir = config_dir(&[(
        "daemon.afk",
        "import \"std:test\" as sh\n\ngo :: proc() -> int {\n  return 1\n}\n",
    )]);
    let report = typecheck(dir.path(), &[], &[]);
    assert!(
        report.contains("\"sh\" is a reserved word and cannot be a name"),
        "{report}"
    );
}

#[test]
fn a_member_s_word_is_left_to_the_checker_and_reported_once() {
    // `High` names nothing in scope, but it is a member of `Level`: the resolver leaves it to
    // the checker, which finds no enum expected where `x := High` stands and reports it, and
    // that is the one diagnostic, with the enum written in full. `Err(…)` is the same for a
    // result, and a misspelt `Errr(…)` is no member's, so the resolver's own unknown name.
    let src = "Level :: enum { High }\n\nx :: proc() {\n  _y := High\n}\n";
    let dir = config_dir(&[("daemon.afk", src)]);
    let report = typecheck(dir.path(), &[], &[]);
    assert_eq!(report.matches("error: ").count(), 1, "{report}");
    assert!(report.contains("error: unknown name \"High\""), "{report}");
    assert!(
        report.contains("hint: did you mean Level.High?"),
        "{report}"
    );
    let src = "half :: proc(n: int) -> result[int, str] {\n  if n < 0 {\n    return Err(\"負 — \
               #{n}\")\n  }\n  Errr(n)\n}\n\nX :: [ 1 2 ]\n";
    let dir = config_dir(&[("daemon.afk", src)]);
    let report = typecheck(dir.path(), &[], &[]);
    for said in [
        "error: missing `,` between list items",
        "error: unknown name \"Errr\"",
    ] {
        assert!(report.contains(said), "{said}:\n{report}");
    }
    assert!(!report.contains("unknown name \"Err\""), "{report}");
}

#[test]
fn jail_called_to_enter_a_block_is_an_unknown_name_with_no_hint_toward_jailed() {
    // The prelude has no `jail` function now (decision 283): a block is confined by
    // `jailed NAME { }`, and the old call is the plain unknown name, as `sandbox(x)` is. The
    // word stays a definition kind and a service's setting.
    let src = "import \"afkd\"; import \"svc:manual\"\n\nbox :: jail { network [ ] }\n\n\
               go :: service(manual) {\n  jail box\n  on_run proc(run: afkd.Run) {\n    \
               with jail(box) {\n      $ echo \"囲い\"\n    }\n  }\n}\n";
    let dir = config_dir(&[("daemon.afk", src)]);
    let report = typecheck(dir.path(), &[], &[]);
    assert!(report.contains("error: unknown name \"jail\""), "{report}");
    assert_eq!(report.matches("error: ").count(), 1, "{report}");
    for hint in report.lines().filter(|line| line.contains("hint:")) {
        assert!(!hint.contains("jailed"), "{hint}\n{report}");
    }
}

#[test]
fn sandbox_is_an_unknown_name_with_no_hint_toward_jail() {
    // What a jail was called is no word of the language now (ADR-0069): an unknown type
    // where a type is written, an unknown setting where a service sets it, an unknown name
    // where a scope is entered, and an ordinary name where one is declared. The source is
    // inline, so no tracked path or case spells the word.
    let src = "import \"afkd\"; import \"svc:manual\"\n\nx :: sandbox { network [ ] }\n\n\
               go :: service(manual) {\n  sandbox x\n  on_run proc(run: afkd.Run) {\n    \
               with sandbox(x) {\n      $ echo \"囲い\"\n    }\n  }\n}\n\n\
               take :: proc(s: afkd.Sandbox) { }\n";
    let dir = config_dir(&[("daemon.afk", src)]);
    let report = typecheck(dir.path(), &[], &[]);
    for said in [
        "error: unknown type \"sandbox\"",
        "error: unknown setting \"sandbox\" for service(manual)",
        "error: unknown name \"sandbox\"",
        "error: unknown type \"afkd.Sandbox\"",
    ] {
        assert!(report.contains(said), "{said}:\n{report}");
    }
    // The hints are the plain ones: none says to write `jail` in its place.
    for hint in report.lines().filter(|line| line.contains("hint:")) {
        for toward in [
            "did you mean",
            "renamed",
            "write jail",
            "write afkd.Jail",
            "use jail",
        ] {
            assert!(!hint.contains(toward), "{hint}\n{report}");
        }
    }

    // And it is an ordinary local name.
    let dir = config_dir(&[(
        "daemon.afk",
        "named :: proc() -> int {\n  sandbox := 3\n  sandbox\n}\n",
    )]);
    assert_typecheck(dir.path(), &[], &[], "");
}
