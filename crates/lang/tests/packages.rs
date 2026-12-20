//! The package loader over real directory trees (reference §12, §13.10, §15.1): a directory
//! is a package, imports are paths from the config root, per-file imports, conf packs and
//! companion config files, what a load holds, and the trees no case can hold
//! (permissions, symlinks, unreadable files). The `package` line's error and the §16.3
//! "Packages" errors are the conformance cases in `tests/conformance/packages/`; the
//! `daemon` block's are in `tests/conformance/daemon/`, and what a companion's config
//! file reports, and that a leftover `.conf` is not read, is in
//! `tests/conformance/config_files/`.

use std::fs;
use std::path::Path;

use afkd_lang::package::MAX_FILE_BYTES;
use afkd_lang::{
    load, load_from, resolve, Diagnostic, InstalledPlugin, LoadOptions, LoadedFile, LoadedPackage,
    PackageOrigin, PluginShape, Program, Tests, Tree,
};
use tempfile::TempDir;

use crate::support::{self, env_of, rendered, values, with_env};

/// A `.afk` file that is an error wherever it is read.
const BROKEN: &str = "this is not a package\nx :: (\n";

/// A config directory holding `files`, each a `/`-separated path and its text.
fn tree(files: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::tempdir().expect("a temp dir");
    for (path, text) in files {
        write(&dir.path().join(path), text);
    }
    dir
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().expect("file has a parent")).expect("create dir");
    fs::write(path, text).expect("write file");
}

/// Plugin `name` installed under `dir`'s `plugins/`.
fn plugin(dir: &TempDir, name: &str, shape: PluginShape) -> InstalledPlugin {
    InstalledPlugin {
        name: name.into(),
        dir: dir.path().join("plugins").join(name),
        shape,
    }
}

/// Loads `dir`'s `daemon.afk`.
fn load_tree(dir: &TempDir, installed: &[InstalledPlugin]) -> Program {
    let opts = LoadOptions {
        installed,
        by_hand: false,
        agents: support::agents(),
        tests: Tests::Skip,
    };
    load(&dir.path().join("daemon.afk"), &opts)
}

#[track_caller]
fn assert_rendered(dir: &TempDir, installed: &[InstalledPlugin], expected: &str) {
    assert_eq!(
        load_tree(dir, installed).render_diagnostics(),
        expected,
        "the rendered diagnostics"
    );
}

/// The loaded packages' names.
fn packages(program: &Program) -> Vec<&str> {
    program.packages.keys().map(String::as_str).collect()
}

/// The display paths of a loaded package's files.
fn files<'p>(program: &'p Program, package: &LoadedPackage) -> Vec<&'p str> {
    package
        .files
        .iter()
        .map(|file| program.source(file.id).path())
        .collect()
}

/// Each package import of `package`'s file `index`, as `(name, path, loaded)`.
fn package_imports(package: &LoadedPackage, index: usize) -> Vec<(&str, &str, bool)> {
    package.files[index]
        .imports
        .packages
        .iter()
        .map(|i| (i.name.as_str(), i.path.as_str(), i.loaded))
        .collect()
}

#[test]
fn the_selfdev_fixture_loads_clean() {
    // §24's three-package tree, read in place.
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/selfdev/daemon.afk");
    let kanban = InstalledPlugin {
        name: "@test/kanban".into(),
        dir: "/nonexistent/plugins/@test/kanban".into(),
        shape: PluginShape::Provider,
    };
    let installed = [kanban];
    let opts = LoadOptions {
        installed: &installed,
        by_hand: false,
        agents: support::agents(),
        tests: Tests::Skip,
    };
    let program = load(&entry, &opts);
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(packages(&program), ["main", "selfdev", "shared"]);

    let selfdev = &program.packages["selfdev"];
    assert_eq!(selfdev.origin, PackageOrigin::Tree);
    assert_eq!(selfdev.path.as_deref(), Some("selfdev"));
    assert_eq!(files(&program, selfdev), ["selfdev/selfdev.afk"]);
    assert_eq!(package_imports(selfdev, 0), [("shared", "shared", true)]);
    let names: Vec<&str> = selfdev.files[0]
        .imports
        .plugins
        .iter()
        .map(|i| i.name.as_str())
        .collect();
    assert_eq!(names, ["@test/kanban"]);
    assert_eq!(files(&program, &program.packages["main"]), ["daemon.afk"]);
    assert_eq!(program.packages["main"].path, None);
    assert_eq!(
        files(&program, &program.packages["shared"]),
        ["shared/queues.afk"]
    );

    // Without the plugin installed, its import is the one error.
    let program = load(
        &entry,
        &LoadOptions {
            installed: &[],
            by_hand: false,
            agents: support::agents(),
            tests: Tests::Skip,
        },
    );
    assert_eq!(
        program.render_diagnostics(),
        r#"selfdev/selfdev.afk:12:8: error: plugin "@test/kanban" is not installed
import "@test/kanban"
       ^^^^^^^^^^^^^^
  hint: `afk plugins` lists what is installed; `afk install <source>` adds a plugin
"#
    );
}

#[test]
fn a_tree_without_package_lines_loads() {
    // A tree without package lines: the root is main, whatever it is called; every other package is
    // a directory, imported by its path from the root and named by that whole path.
    let dir = tree(&[
        (
            "daemon.afk",
            "#!/usr/bin/env afk\n// the daemon: no package line anywhere\nimport \"shared\"; import \"afkd\"; import \"svc:manual\"\nimport \"clients/acme\"\n\nwelcome :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    shared.greet(\"main\")\n  }\n}\n",
        ),
        ("extra.afk", "REPO :: \"/srv/afkd\"\n"),
        (
            "shared/queues.afk",
            "develop :: queue { capacity 1 }\n\ngreet :: proc(who: str) {\n  $ echo hello #{who}\n}\n",
        ),
        // A subdirectory is a package of its own, and nothing imports this one.
        ("shared/drafts/wip.afk", BROKEN),
        (
            "clients/acme/請求.afk",
            "import \"shared\"; import \"afkd\"; import \"svc:manual\"\n\ny :: service(manual) {\n  description \"Acme — 請求書の送付\"\n  on_run proc(_run: afkd.Run) {\n    shared.greet(\"acme\")\n  }\n}\n",
        ),
    ]);
    let program = load_tree(&dir, &[]);
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(packages(&program), ["clients/acme", "main", "shared"]);

    let main = &program.packages["main"];
    assert_eq!(files(&program, main), ["daemon.afk", "extra.afk"]);
    assert_eq!(
        package_imports(main, 0),
        [("shared", "shared", true), ("acme", "clients/acme", true)]
    );
    let acme = &program.packages["clients/acme"];
    assert_eq!(acme.path.as_deref(), Some("clients/acme"));
    assert_eq!(acme.dir, dir.path().join("clients/acme"));
    assert_eq!(files(&program, acme), ["clients/acme/請求.afk"]);
    let shared = &program.packages["shared"];
    assert_eq!(shared.path.as_deref(), Some("shared"));
    assert_eq!(files(&program, shared), ["shared/queues.afk"]);
    // An import's path span is the string, quotes included.
    let import = &main.files[0].imports.packages[1];
    let text = program.source(main.files[0].id).text();
    assert_eq!(
        &text[import.path_span.start..import.path_span.end],
        "\"clients/acme\""
    );

    // Identities are `package.name`, the package being the directory's path (§3.6).
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    assert_eq!(rendered(&program, &resolved.diagnostics), "");
    assert_eq!(
        values(&resolved, "shared"),
        r"develop [shared.develop] = -
greet [shared.greet] = -
"
    );
    assert_eq!(
        values(&resolved, "clients/acme"),
        r"y [clients/acme.y] = -
"
    );
    assert_eq!(
        values(&resolved, "main"),
        r#"REPO [REPO] = "/srv/afkd"
welcome [welcome] = -
"#
    );
}

/// A service for the package `name`, run by hand and named for the package.
fn webapp_service(name: &str) -> String {
    format!(
        "import \"afkd\"; import \"svc:manual\"\n\nbuild_service :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n    $ echo {name}\n  }}\n}}\n"
    )
}

#[test]
fn two_packages_ending_alike_load_each_under_its_whole_path() {
    // `harbor/webapp` and `wharf/webapp` end in one name and are two packages: each is
    // keyed, identified and grouped by its path, and a root package keeps its one segment.
    let main = "import \"afkd\"; import \"svc:manual\"\nimport \"harbor/webapp\"\nimport \"wharf/webapp\" as wharf_webapp\nimport \"shared\"\n";
    let dir = tree(&[
        ("daemon.afk", main),
        ("harbor/webapp/app.afk", webapp_service("harbor").as_str()),
        ("wharf/webapp/app.afk", webapp_service("wharf").as_str()),
        (
            "shared/shared.afk",
            "import \"afkd\"; import \"svc:manual\"\n\ncleanup :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ echo shared\n  }\n}\n",
        ),
    ]);
    let program = load_tree(&dir, &[]);
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(
        packages(&program),
        ["harbor/webapp", "main", "shared", "wharf/webapp"]
    );
    let webapp = &program.packages["harbor/webapp"];
    assert_eq!(webapp.name, "harbor/webapp");
    assert_eq!(webapp.path.as_deref(), Some("harbor/webapp"));
    assert_eq!(
        package_imports(&program.packages["main"], 0)
            .iter()
            .map(|(name, path, _)| (*name, *path))
            .collect::<Vec<_>>(),
        [
            ("webapp", "harbor/webapp"),
            ("webapp", "wharf/webapp"),
            ("shared", "shared")
        ]
    );

    let schemas = support::TestSchemas::new();
    let env = |_: &str| None;
    let outcome = afkd_lang::load_config(
        &dir.path().join("daemon.afk"),
        &afkd_lang::ConfigOptions {
            installed: &[],
            schemas: &schemas,
            env: &env,
            hostname: &|| "build-01".to_owned(),
            zone: None,
            by_hand: false,
            tests: Tests::Skip,
        },
    );
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    let config = outcome.config.expect("a clean tree lowers");
    let groups: Vec<(&str, &str)> = config
        .services
        .iter()
        .map(|s| (s.name.as_str(), s.group.as_str()))
        .collect();
    assert_eq!(
        groups,
        [
            ("harbor/webapp.build_service", "harbor/webapp"),
            ("shared.cleanup", "shared"),
            ("wharf/webapp.build_service", "wharf/webapp"),
        ]
    );
}

#[test]
fn a_file_with_a_package_line_still_joins_its_directory_s_package() {
    // The directory names the package, so a file whose `package` line names another one
    // still joins its directory's, and nothing cascades. The line's error is
    // `packages/a_package_line_is_an_error`'s.
    let dir = tree(&[
        (
            "daemon.afk",
            "package main\n\nimport \"shared\"\nimport \"@local/notes\"\n",
        ),
        (
            "extra.afk",
            "package selfdev\n\nPROMPTS :: \"docs/agents\"\n",
        ),
        ("shared/queues.afk", "package shared\n\ndevelop :: queue\n"),
        ("shared/procs.afk", "greet :: proc() { }\npackage shared\n"),
        (
            "plugins/@local/notes/agents.afk",
            "package notes\nLIMIT :: 3\n",
        ),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    let program = load_tree(&dir, &installed);
    assert!(program.has_errors());
    assert_eq!(packages(&program), ["main", "notes", "shared"]);
    assert_eq!(
        files(&program, &program.packages["main"]),
        ["daemon.afk", "extra.afk"]
    );
    assert_eq!(
        files(&program, &program.packages["shared"]),
        ["shared/procs.afk", "shared/queues.afk"]
    );
    assert_eq!(
        files(&program, &program.packages["notes"]),
        ["plugins/@local/notes/agents.afk"]
    );
}

#[test]
fn a_missing_import_directory_loads_nothing() {
    // The imports load nothing, so a use of their names reports nothing more. Their
    // errors are `packages/a_missing_import_directory`'s.
    let dir = tree(&[
        (
            "daemon.afk",
            "import \"shard\"\nimport \"clients/acme\"\nimport \"notes\"\nimport \"extra.afk\"\n",
        ),
        ("extra.afk", ""),
        ("shared/queues.afk", ""),
        ("notes/README.md", "# notes\n"),
    ]);
    let program = load_tree(&dir, &[]);
    assert_eq!(packages(&program), ["main"]);
    let main = &program.packages["main"];
    assert!(package_imports(main, 0)
        .iter()
        .all(|(_, _, loaded)| !loaded));
}

#[test]
fn two_packages_named_alike_by_their_last_segment_both_load() {
    // A package is named by its whole path, so `a/util` and `b/util` are two packages: both
    // load, in every file that imports them, each bound as `util` where it is imported. The
    // loads are `packages/two_directories_ending_alike_are_two_packages`'.
    let dir = tree(&[
        ("daemon.afk", "import \"a/util\"\n"),
        ("extra.afk", "import \"b/util\"\n"),
        ("more.afk", "import \"b/util\"\n"),
        ("a/util/x.afk", "LIMIT :: 3\n"),
        ("b/util/y.afk", "LIMIT :: 4\n"),
    ]);
    let program = load_tree(&dir, &[]);
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(packages(&program), ["a/util", "b/util", "main"]);
    assert_eq!(program.packages["a/util"].path.as_deref(), Some("a/util"));
    assert_eq!(program.packages["b/util"].path.as_deref(), Some("b/util"));
    let main = &program.packages["main"];
    assert_eq!(package_imports(main, 0), [("util", "a/util", true)]);
    assert_eq!(package_imports(main, 1), [("util", "b/util", true)]);
    assert_eq!(package_imports(main, 2), [("util", "b/util", true)]);
}

#[test]
fn an_unimported_directory_is_never_read() {
    let dir = tree(&[
        ("daemon.afk", "import \"shared\"\n"),
        ("shared/queues.afk", "develop :: queue\n"),
        // None of these is imported, or a file of a package that is.
        ("old/daemon.afk", BROKEN),
        ("old/selfdev.afk", "import \"older\"\n"),
        ("shared/drafts/wip.afk", BROKEN),
        ("runs/afkd.develop/260928-145612/copy.afk", BROKEN),
        ("plugins/@local/notes/agents.afk", BROKEN),
        ("旧 copy é/x.afk", BROKEN),
        // Nor is a hidden or non-`.afk` file in the root.
        (".scratch.afk", BROKEN),
        (".git/config.afk", BROKEN),
        ("notes.txt", BROKEN),
        ("stale.conf", BROKEN),
        ("shared/review.afk", "discuss :: queue\n"),
    ]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = dir.path().join("locked");
        write(&locked.join("x.afk"), BROKEN);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    }
    let program = load_tree(&dir, &[]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = dir.path().join("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(packages(&program), ["main", "shared"]);
    assert_eq!(files(&program, &program.packages["main"]), ["daemon.afk"]);
    assert_eq!(
        files(&program, &program.packages["shared"]),
        ["shared/queues.afk", "shared/review.afk"]
    );
    // Only the files of loaded packages were read.
    let read: Vec<&str> = program
        .sources
        .iter()
        .map(afkd_lang::SourceFile::path)
        .collect();
    assert_eq!(
        read,
        ["daemon.afk", "shared/queues.afk", "shared/review.afk"]
    );
}

#[cfg(unix)]
#[test]
fn symlinks_are_followed() {
    use std::os::unix::fs::symlink;
    let dir = tree(&[("daemon.afk", "import \"lib\"\n")]);
    let outside = tempfile::tempdir().unwrap();
    write(&outside.path().join("extra.afk"), "X :: 1\n");
    write(&outside.path().join("lib/lib.afk"), "Y :: 2\n");
    write(&outside.path().join("lib/linked.afk"), "Z :: 3\n");
    symlink(
        outside.path().join("extra.afk"),
        dir.path().join("extra.afk"),
    )
    .unwrap();
    symlink(outside.path().join("lib"), dir.path().join("lib")).unwrap();
    let program = load_tree(&dir, &[]);
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(
        files(&program, &program.packages["main"]),
        ["daemon.afk", "extra.afk"]
    );
    assert_eq!(
        files(&program, &program.packages["lib"]),
        ["lib/lib.afk", "lib/linked.afk"]
    );
}

#[test]
fn imports_are_per_file() {
    let dir = tree(&[
        ("daemon.afk", "import \"apps\"\n"),
        (
            "apps/agents.afk",
            "// the agents\n\nimport \"shared\"\nimport \"@test/kanban\" as board\n",
        ),
        ("apps/services.afk", "import \"@acme/kanban\"\n"),
        ("shared/queues.afk", ""),
    ]);
    let installed = [
        plugin(&dir, "@test/kanban", PluginShape::Provider),
        plugin(&dir, "@acme/kanban", PluginShape::Provider),
    ];
    let program = load_tree(&dir, &installed);
    assert_eq!(program.render_diagnostics(), "");

    let apps = &program.packages["apps"];
    let plugins_of = |file: usize| -> Vec<(&str, Option<&str>)> {
        let imports = &apps.files[file].imports.plugins;
        imports
            .iter()
            .map(|i| (i.name.as_str(), i.alias.as_ref().map(|a| a.name.as_str())))
            .collect()
    };
    assert_eq!(package_imports(apps, 0), [("shared", "shared", true)]);
    assert_eq!(plugins_of(0), [("@test/kanban", Some("board"))]);
    assert_eq!(package_imports(apps, 1), Vec::<(&str, &str, bool)>::new());
    assert_eq!(plugins_of(1), [("@acme/kanban", None)]);
    // Each import's span is its whole line.
    let agents = &apps.files[0];
    let source = program.source(agents.id);
    let span = agents.imports.plugins[0].span;
    assert_eq!(
        &source.text()[span.start..span.end],
        "import \"@test/kanban\" as board"
    );
}

#[test]
fn a_conf_pack_loads_through_its_import() {
    let dir = tree(&[
        ("daemon.afk", "// 監視\n\nimport \"@local/notes\"\n"),
        (
            "plugins/@local/notes/agents.afk",
            "// the pack's agents\n\ntriage :: agent(claude) { model \"opus\" }\n",
        ),
        ("plugins/@local/notes/services.afk", ""),
        (
            "plugins/@local/notes/afkd-plugin.toml",
            "shape = \"conf-pack\"\n",
        ),
        ("plugins/@local/notes/.draft.afk", BROKEN),
        ("plugins/@local/notes/old/services.afk", BROKEN),
        ("plugins/@local/notes/drafts.afk/services.afk", BROKEN),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    let program = load_tree(&dir, &installed);
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(packages(&program), ["main", "notes"]);
    let notes = &program.packages["notes"];
    assert_eq!(
        notes.origin,
        PackageOrigin::ConfPack {
            plugin: "@local/notes".into()
        }
    );
    assert_eq!(notes.path, None);
    assert_eq!(
        files(&program, notes),
        [
            "plugins/@local/notes/agents.afk",
            "plugins/@local/notes/services.afk"
        ]
    );

    // Not imported, the pack is never read, broken files and all.
    let dir = tree(&[
        ("daemon.afk", ""),
        ("plugins/@local/notes/agents.afk", BROKEN),
        ("plugins/@local/notes/services.afk", BROKEN),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    let program = load_tree(&dir, &installed);
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(packages(&program), ["main"]);
}

#[test]
fn a_conf_pack_imported_under_as_keeps_its_identity() {
    // `as` renames a pack in its file with no clash to settle; the package is still its
    // leaf, so its identities are `notes.<name>` (§16.6).
    let dir = tree(&[
        (
            "daemon.afk",
            "import \"@local/notes\" as other\n\nX     :: other.LIMIT\nLABEL :: \"#{other.TITLE} — 監視\"\n",
        ),
        (
            "plugins/@local/notes/limits.afk",
            "LIMIT :: 3\nTITLE :: \"ノート\"\n",
        ),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    let program = load_tree(&dir, &installed);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&installed, &env));
    assert_eq!(
        program.render_diagnostics() + &rendered(&program, &resolved.diagnostics),
        ""
    );
    assert_eq!(packages(&program), ["main", "notes"]);
    assert_eq!(
        values(&resolved, "main"),
        "LABEL [LABEL] = \"ノート — 監視\"\nX [X] = 3\n"
    );
    assert_eq!(
        values(&resolved, "notes"),
        "LIMIT [notes.LIMIT] = 3\nTITLE [notes.TITLE] = \"ノート\"\n"
    );
}

#[test]
fn companion_config_files_load() {
    let dir = tree(&[
        ("daemon.afk", ""),
        // A companion's config file that reads its token from the environment.
        (
            "plugins/@examples/web_ui.afk",
            "// ~/.config/afkd/plugins/@examples/web_ui.afk\nport  8080\ntheme Dark\ntoken env.get(\"WEB_UI_TOKEN\") ?? \"REPLACE_ME\"\n",
        ),
        ("plugins/@examples/web_ui/afkd-plugin.toml", "shape = \"companion\"\n"),
        ("plugins/@local/notifier.afk", "package notifier\nchannel \"#ops\"\n"),
        // A provider's own settings file is read as a companion's is.
        (
            "plugins/@test/kanban.afk",
            "token  env.get(\"KANBAN_TOKEN\") ?? \"トークン\"\nboards [\"看板 one\", \"two words\"]\n",
        ),
    ]);
    let installed = [
        plugin(&dir, "@examples/web_ui", PluginShape::Companion),
        plugin(&dir, "@local/notifier", PluginShape::Companion),
        plugin(&dir, "@local/pager", PluginShape::Companion),
        plugin(&dir, "@test/kanban", PluginShape::Provider),
    ];
    let program = load_tree(&dir, &installed);
    // `@local/pager` has no file, so it runs on its manifest's defaults.
    let configs: Vec<&str> = program.plugin_configs.keys().map(String::as_str).collect();
    assert_eq!(
        configs,
        ["@examples/web_ui", "@local/notifier", "@test/kanban"]
    );
    let kanban = &program.plugin_configs["@test/kanban"];
    assert_eq!(kanban.diagnostics, Vec::<Diagnostic>::new());
    let keys: Vec<&str> = kanban
        .body
        .settings
        .iter()
        .map(|s| s.key.name.as_str())
        .collect();
    assert_eq!(keys, ["token", "boards"]);
    let web_ui = &program.plugin_configs["@examples/web_ui"];
    assert_eq!(web_ui.diagnostics, Vec::<Diagnostic>::new());
    let keys: Vec<&str> = web_ui
        .body
        .settings
        .iter()
        .map(|s| s.key.name.as_str())
        .collect();
    assert_eq!(keys, ["port", "theme", "token"]);
    let notifier = &program.plugin_configs["@local/notifier"];
    assert_eq!(notifier.body.settings[0].key.name, "channel");
}

#[test]
fn leftover_conf_settings_files_are_not_read() {
    let dir = tree(&[
        ("daemon.afk", ""),
        (
            "top.conf",
            "// 監視 dashboard, left from before `.afk` took the name\nendpoint \"orion:8788\"\ncolor    truecolor\n",
        ),
        // A directory nothing imports.
        ("sub/top.conf", BROKEN),
        (
            "plugins/@examples/web_ui.afk",
            "port  8080\ntheme \"ダーク\"\n",
        ),
        ("plugins/@examples/web_ui/afkd-plugin.toml", "shape = \"companion\"\n"),
        ("plugins/@examples/web_ui.conf", "port  9090\ntheme light\n"),
        ("plugins/@nobody/gone.conf", BROKEN),
    ]);
    let installed = [plugin(&dir, "@examples/web_ui", PluginShape::Companion)];
    let program = load_tree(&dir, &installed);
    // The companion's settings come from its `.afk` file alone.
    let web_ui = &program.plugin_configs["@examples/web_ui"];
    let port = &web_ui.body.settings[0];
    assert_eq!(port.key.name, "port");
    let source = program.source(web_ui.file.expect("read into the program"));
    assert_eq!(source.path(), "plugins/@examples/web_ui.afk");
    // No `.conf` is read, nor named: the load says nothing at all.
    let rendered = program.render_diagnostics();
    assert!(rendered.is_empty(), "{rendered}");
}

#[test]
fn unreadable_files_are_errors() {
    let dir = tree(&[
        ("daemon.afk", "import \"apps\"\n"),
        ("apps/selfdev.afk", ""),
    ]);
    fs::write(dir.path().join("apps/latin1.afk"), b"// caf\xe9\n").unwrap();
    assert_rendered(
        &dir,
        &[],
        r"apps/latin1.afk:1:1: error: the file is not UTF-8 text

^
  hint: save it as UTF-8
",
    );

    // A missing entry file loads an empty `main` and stops there.
    let empty = tempfile::tempdir().unwrap();
    let program = load_tree(&empty, &[]);
    assert!(program
        .render_diagnostics()
        .starts_with("daemon.afk:1:1: error: cannot read the file: No such file or directory"));
    assert_eq!(packages(&program), ["main"]);
    assert_eq!(program.packages["main"].files, Vec::<LoadedFile>::new());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = tree(&[("daemon.afk", "import \"locked\"\n")]);
        let locked = dir.path().join("locked");
        write(&locked.join("x.afk"), BROKEN);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it anyway; the check only means something without that.
        if fs::read_dir(&locked).is_err() {
            let program = load_tree(&dir, &[]);
            let rendered = program.render_diagnostics();
            assert!(
                rendered
                    .contains("locked/:1:1: error: cannot read the directory: Permission denied"),
                "{rendered}"
            );
            assert_eq!(packages(&program), ["main"]);
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn a_tree_held_in_memory_loads_as_it_does_from_disk() {
    // The site's checker loads from memory, so every reach the loader makes into a tree —
    // a file, a directory listing, a directory test, a companion's or provider's config file and
    // the plugins dir's walk — must read the same there: the same diagnostics, word for word,
    // and the same packages and files. One tree exercises each, with unicode in its text.
    let written: &[(&str, &str)] = &[
        (
            "daemon.afk",
            "// 監視 the tree\nimport \"tools\"\nimport \"shared/agents\"\nimport \"missing\"\n\
             import \"notes\"\nimport \"@acme/pack\"\nimport \"Bad-Name\"\n",
        ),
        ("helpers.afk", "LIMIT :: 3\n"),
        (".draft.afk", BROKEN),
        ("top.conf", "color truecolor\n"),
        (
            "tools/tools.afk",
            "import \"shared/agents\"\nRETRIES :: 2 // ✓\n",
        ),
        ("tools/z_more.afk", "x :: (\n"),
        ("shared/agents/agents.afk", "MODEL :: \"opus — 最上\"\n"),
        ("notes/readme.md", "not a package\n"),
        ("Bad-Name/x.afk", ""),
        ("plugins/@acme/pack/pack.afk", "PACK :: 1\n"),
        (
            "plugins/@examples/web_ui.afk",
            "port 8080\ntheme \"ダーク\"\n",
        ),
        ("plugins/@examples/web_ui.conf", "port 9090\n"),
        ("plugins/@test/kanban.afk", BROKEN),
        ("plugins/@nobody/gone.afk", BROKEN),
    ];
    let on_disk = tree(written);
    let installed = |root: &Path| {
        [
            ("@acme/pack", PluginShape::ConfPack),
            ("@examples/web_ui", PluginShape::Companion),
            ("@test/kanban", PluginShape::Provider),
        ]
        .map(|(name, shape)| InstalledPlugin {
            name: name.into(),
            dir: root.join("plugins").join(name),
            shape,
        })
    };
    let disk_installed = installed(on_disk.path());
    let disk = load_tree(&on_disk, &disk_installed);

    let held: std::collections::BTreeMap<String, String> = written
        .iter()
        .map(|(path, text)| (path.to_string(), text.to_string()))
        .collect();
    let memory_installed = installed(Path::new(""));
    let memory = load_from(
        Tree::Memory(&held),
        Path::new("daemon.afk"),
        &LoadOptions {
            installed: &memory_installed,
            by_hand: false,
            agents: support::agents(),
            tests: Tests::Skip,
        },
    );

    let rendered = disk.render_diagnostics();
    assert_eq!(memory.render_diagnostics(), rendered);
    for needle in [
        "no package directory \"missing\"",
        "\"notes/\" holds no .afk file",
        "importable directories: tools",
        "Bad-Name",
        "tools/z_more.afk:2:1: error",
        // A provider's settings file is read, so its text is judged.
        "plugins/@test/kanban.afk:1:9: error",
        "plugins/@nobody/gone.afk:1:1: warning",
    ] {
        assert!(
            rendered.contains(needle),
            "{needle:?} is not in:\n{rendered}"
        );
    }
    assert!(!rendered.contains(".draft"), "{rendered}");
    // A leftover `top.conf` and `plugins/@scope/name.conf` are not read, so not named.
    assert!(!rendered.contains(".conf"), "{rendered}");
    assert_eq!(packages(&memory), packages(&disk));
    assert_eq!(packages(&disk), ["main", "pack", "shared/agents", "tools"]);
    for (name, package) in &disk.packages {
        assert_eq!(
            files(&memory, &memory.packages[name]),
            files(&disk, package),
            "{name}"
        );
    }
    assert_eq!(
        files(&disk, &disk.packages["main"]),
        ["daemon.afk", "helpers.afk"]
    );
    let configs = |program: &Program| -> Vec<(String, Vec<String>)> {
        program
            .plugin_configs
            .iter()
            .map(|(name, file)| {
                let keys = file
                    .body
                    .settings
                    .iter()
                    .map(|s| s.key.name.clone())
                    .collect();
                (name.clone(), keys)
            })
            .collect()
    };
    assert_eq!(configs(&memory), configs(&disk));
    assert_eq!(
        configs(&disk),
        [
            (
                "@examples/web_ui".to_owned(),
                vec!["port".to_owned(), "theme".to_owned()]
            ),
            // What of the broken file parsed: its first word, as a key.
            ("@test/kanban".to_owned(), vec!["this".to_owned()]),
        ]
    );
}

#[test]
fn a_memory_tree_holds_nothing_outside_its_root() {
    // A path that climbs out or is absolute names no file of a memory tree, so an import
    // cannot reach past the files it was handed.
    let held = std::collections::BTreeMap::from([
        (
            "daemon.afk".to_owned(),
            "import \"../outside\"\n".to_owned(),
        ),
        ("lib/lib.afk".to_owned(), String::new()),
    ]);
    let program = load_from(
        Tree::Memory(&held),
        Path::new("daemon.afk"),
        &LoadOptions {
            installed: &[],
            by_hand: false,
            agents: support::agents(),
            tests: Tests::Skip,
        },
    );
    assert!(program.has_errors(), "{}", program.render_diagnostics());
    assert_eq!(packages(&program), ["main"]);

    let program = load_from(
        Tree::Memory(&held),
        Path::new("/daemon.afk"),
        &LoadOptions {
            installed: &[],
            by_hand: false,
            agents: support::agents(),
            tests: Tests::Skip,
        },
    );
    assert!(program
        .render_diagnostics()
        .contains("cannot read the file: entity not found"));
}

#[test]
fn a_package_lists_its_files_descriptions_in_file_name_order() {
    let held = std::collections::BTreeMap::from([
        (
            "daemon.afk".to_owned(),
            "/// The daemon.\n\nimport \"tools\"\n".to_owned(),
        ),
        (
            "a.afk".to_owned(),
            "/// Shared 日本 values.\n\nA :: 1\n".to_owned(),
        ),
        (
            "tools/zeta.afk".to_owned(),
            "/// The last one.\n\nZ :: 1\n".to_owned(),
        ),
        (
            "tools/alpha.afk".to_owned(),
            "/// The first one,\n/// over two lines.\n\nimport \"std:fs\"\n".to_owned(),
        ),
        (
            "tools/mid.afk".to_owned(),
            "// not described\nM :: 1\n".to_owned(),
        ),
    ]);
    let program = load_from(
        Tree::Memory(&held),
        Path::new("daemon.afk"),
        &LoadOptions {
            installed: &[],
            by_hand: false,
            agents: support::agents(),
            tests: Tests::Skip,
        },
    );
    assert!(!program.has_errors(), "{}", program.render_diagnostics());

    assert_eq!(
        program.packages["tools"].file_descriptions(),
        [
            (
                Path::new("./tools/alpha.afk"),
                "The first one,\nover two lines."
            ),
            (Path::new("./tools/zeta.afk"), "The last one."),
        ]
    );
    // `main` lists its entry file first, and this lists by name.
    assert_eq!(
        program.packages["main"].files[0].path,
        Path::new("daemon.afk")
    );
    assert_eq!(
        program.packages["main"].file_descriptions(),
        [
            (Path::new("./a.afk"), "Shared 日本 values."),
            (Path::new("daemon.afk"), "The daemon."),
        ]
    );
}

#[test]
fn a_memory_tree_reads_a_conf_pack_installed_on_disk() {
    // A joined machine's config is held in memory, and the conf pack it imports is installed
    // under the machine's plugins directory: the pack's files are read from there.
    let installed_on = tree(&[(
        "plugins/@acme/jobs/jobs.afk",
        "// ジョブ — the pack\nnightly :: 1\n",
    )]);
    let held = std::collections::BTreeMap::from([(
        "daemon.afk".to_owned(),
        "import \"@acme/jobs\"\n// 監視\n".to_owned(),
    )]);
    let installed = [InstalledPlugin {
        name: "@acme/jobs".into(),
        dir: installed_on.path().join("plugins/@acme/jobs"),
        shape: PluginShape::ConfPack,
    }];
    let program = load_from(
        Tree::Memory(&held),
        Path::new("daemon.afk"),
        &LoadOptions {
            installed: &installed,
            by_hand: false,
            agents: support::agents(),
            tests: Tests::Skip,
        },
    );
    assert!(!program.has_errors(), "{}", program.render_diagnostics());
    assert_eq!(packages(&program), ["jobs", "main"]);
    let pack = &program.packages["jobs"];
    assert_eq!(pack.files.len(), 1);
    assert_eq!(
        pack.files[0].path,
        installed_on.path().join("plugins/@acme/jobs/jobs.afk")
    );
}

/// An entry file of exactly `bytes` bytes that loads clean: a declaration, then
/// comment lines of wide and bidi text, the last one padded to the size.
fn file_of(bytes: usize) -> String {
    let mut text = "X :: 1\n".to_owned();
    let line = "// 媒体 ✓ \u{202e}reversed\u{202c} 日本語\n";
    while text.len() + line.len() + 3 < bytes {
        text.push_str(line);
    }
    text.push_str("//");
    text.push_str(&"a".repeat(bytes - text.len() - 1));
    text.push('\n');
    assert_eq!(text.len(), bytes, "the padded text is {bytes} bytes");
    text
}

#[test]
fn a_file_past_4_mib_is_refused_on_disk_and_in_memory() {
    // The browser's checker holds the same rule as `afk validate`: a file of exactly the
    // limit loads, one byte more is refused before it is parsed, with one error at its
    // start, from memory and from disk alike.
    let limit = MAX_FILE_BYTES as usize;
    for (bytes, expected) in [
        (limit, String::new()),
        (
            limit + 1,
            "apps/big.afk:1:1: error: file larger than 4 MiB\n\n^\n  hint: split it into several files in the same directory\n".to_owned(),
        ),
    ] {
        let big = file_of(bytes);
        let written = [("daemon.afk", "import \"apps\"\n"), ("apps/big.afk", big.as_str())];
        let held: std::collections::BTreeMap<String, String> = written
            .iter()
            .map(|(path, text)| (path.to_string(), text.to_string()))
            .collect();
        let memory = load_from(
            Tree::Memory(&held),
            Path::new("daemon.afk"),
            &LoadOptions {
            installed: &[],
            by_hand: false,
            agents: support::agents(),
            tests: Tests::Skip,
        },
        );
        assert_eq!(memory.render_diagnostics(), expected, "{bytes} bytes in memory");
        let dir = tree(&written);
        assert_eq!(
            load_tree(&dir, &[]).render_diagnostics(),
            expected,
            "{bytes} bytes on disk"
        );
        // A refused file joins no package.
        let loaded = files(&memory, &memory.packages["apps"]).len();
        assert_eq!(loaded, usize::from(bytes == limit));
    }
}

#[test]
fn a_script_is_told_from_a_daemon_config_by_its_own_declarations() {
    // §3.7: the entry file's own top-level declarations decide, read from the file alone.
    let script = "import \"afkd\"\n\nmain :: proc(args: list[str]) {\n}\n";
    let service = "import \"afkd\"; import \"svc:manual\"\n\nhello :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ echo 日本\n  }\n}\n";
    let both = format!("{script}\n{}", service.replace("import \"afkd\"; ", ""));
    let dir = tree(&[
        ("s.afk", script),
        ("daemon.afk", service),
        ("both.afk", &both),
        ("const.afk", "main :: \"not a proc\"\n"),
        ("s.txt", script),
        ("dir.afk/x.afk", script),
    ]);
    fs::write(
        dir.path().join("latin1.afk"),
        b"main :: proc(a: list[str]) {\n}\n\xff\n",
    )
    .unwrap();
    let at = |name: &str| dir.path().join(name);
    // (file, is a script however it loads, declares main, its services)
    let rows: [(&str, bool, bool, &[&str]); 8] = [
        ("s.afk", true, true, &[]),
        ("daemon.afk", false, false, &["hello"]),
        ("both.afk", false, true, &["hello"]),
        ("const.afk", false, false, &[]),
        ("s.txt", false, false, &[]),
        ("dir.afk", false, false, &[]),
        ("missing.afk", false, false, &[]),
        ("latin1.afk", false, false, &[]),
    ];
    for (name, script, main, services) in rows {
        assert_eq!(afkd_lang::is_script(&at(name)), script, "{name}");
        assert_eq!(afkd_lang::declares_main(&at(name)), main, "{name}");
        assert_eq!(afkd_lang::service_names(&at(name)), services, "{name}");
    }
    // A file with both is a script by hand and a daemon config otherwise.
    for by_hand in [false, true] {
        let opts = LoadOptions {
            installed: &[],
            by_hand,
            agents: support::agents(),
            tests: Tests::Skip,
        };
        assert_eq!(load(&at("both.afk"), &opts).script, by_hand);
    }

    // A script's load reads it alone, sibling `.afk` files, the stray `plugins/` file
    // and the package beside it unread; a daemon config's beside the same reads its root.
    let tree = tree(&[
        ("s.afk", "main :: proc(args: list[str]) {\n}\n"),
        ("broken.afk", BROKEN),
        ("plugins/@x/y.afk", "token \"t\"\n"),
        ("shared/shared.afk", BROKEN),
        ("daemon.afk", "X :: 1\n"),
    ]);
    let opts = LoadOptions {
        installed: &[],
        by_hand: false,
        agents: support::agents(),
        tests: Tests::Skip,
    };
    let program = load(&tree.path().join("s.afk"), &opts);
    assert!(program.script);
    assert_eq!(rendered(&program, &program.diagnostics), "");
    let read: Vec<&str> = program
        .sources
        .iter()
        .map(afkd_lang::SourceFile::path)
        .collect();
    assert_eq!(read, ["s.afk"]);
    let config = load(&tree.path().join("daemon.afk"), &opts);
    assert!(!config.script);
    let report = rendered(&config, &config.diagnostics);
    assert!(report.contains("broken.afk"), "{report}");
}

#[test]
fn an_afkd_directory_under_the_root_is_reported_at_its_first_package_file() {
    // `import "afkd"` is always the runtime's package, so an `afkd/` package directory under
    // a daemon config's root is an error at its first file in name order, read for its text
    // alone. One with no `.afk` file is no package, and a script never lists its directory.
    // The error and its hint are the case `packages/an_afkd_directory_under_the_root_is_not_read`.
    const BROKEN: &str = "this is not afkd {\n";
    let service = "import \"afkd\"; import \"svc:manual\"\n\nhello :: service(manual) {\n  \
                   on_run proc(run: afkd.Run) {\n    $ echo 夜 — #{run.id}\n  }\n}\n";
    let opts = LoadOptions {
        installed: &[],
        by_hand: false,
        agents: support::agents(),
        tests: Tests::Skip,
    };
    let packaged = tree(&[
        ("daemon.afk", service),
        ("afkd/jobs.afk", BROKEN),
        ("afkd/backup.afk", BROKEN),
        ("afkd/.hidden.afk", BROKEN),
    ]);
    let program = load(&packaged.path().join("daemon.afk"), &opts);
    assert_eq!(
        rendered(&program, &program.diagnostics),
        "afkd/backup.afk:1:1: error: afkd/ is not read, since \"afkd\" is the runtime's package\n\
         this is not afkd {\n\
         ^\n  \
         hint: rename the directory, and import it by its new name\n"
    );

    let notes = tree(&[
        ("daemon.afk", service),
        ("afkd/README.md", "# 夜間ジョブ\n"),
        ("afkd/old/jobs.afk", BROKEN),
    ]);
    let program = load(&notes.path().join("daemon.afk"), &opts);
    assert_eq!(rendered(&program, &program.diagnostics), "");

    let script = tree(&[
        (
            "s.afk",
            "import \"afkd\"\n\nmain :: proc(args: list[str]) {\n  _ = afkd.reload()\n}\n",
        ),
        ("afkd/jobs.afk", BROKEN),
    ]);
    let program = load(&script.path().join("s.afk"), &opts);
    assert!(program.script);
    assert_eq!(rendered(&program, &program.diagnostics), "");
}

/// Loads `dir`'s `daemon.afk`, with no plugin installed, as `tests` says (§3.8).
fn load_tests(dir: &TempDir, tests: Tests<'_>) -> Program {
    let opts = LoadOptions {
        installed: &[],
        by_hand: false,
        agents: support::agents(),
        tests,
    };
    load(&dir.path().join("daemon.afk"), &opts)
}

/// What package `shared` holds, and a test of it.
const COMMITS: &str = "check_commit :: proc(message: str) -> bool {\n  return message != \"\"\n}\n";
const COMMITS_TEST: &str = "test \"accepts 日本\" {\n  _ = check_commit(\"fix: 日本\")\n}\n";

#[test]
fn a_test_file_is_read_only_by_a_load_that_checks_or_runs_tests() {
    // `_test.afk` files are no package files (§3.8): `Skip` reads none, a broken one included,
    // and every other value reads each after every package file, flagged as a test file.
    let dir = tree(&[
        ("daemon.afk", "import \"shared\"\n"),
        ("shared/commits.afk", COMMITS),
        ("shared/commits_test.afk", COMMITS_TEST),
        ("main_test.afk", BROKEN),
    ]);
    let skipped = load_tests(&dir, Tests::Skip);
    assert_eq!(skipped.render_diagnostics(), "");
    assert_eq!(packages(&skipped), ["main", "shared"]);
    assert_eq!(files(&skipped, &skipped.packages["main"]), ["daemon.afk"]);
    assert_eq!(
        files(&skipped, &skipped.packages["shared"]),
        ["shared/commits.afk"]
    );
    assert!(skipped.loaded_files().all(|file| !file.test));

    for tests in [Tests::Check, Tests::Run(&[])] {
        let checked = load_tests(&dir, tests);
        let rendered = checked.render_diagnostics();
        assert!(rendered.starts_with("main_test.afk:"), "{rendered}");
        assert_eq!(
            files(&checked, &checked.packages["main"]),
            ["daemon.afk", "main_test.afk"]
        );
        assert_eq!(
            files(&checked, &checked.packages["shared"]),
            ["shared/commits.afk", "shared/commits_test.afk"]
        );
        let (test, package): (Vec<_>, Vec<_>) = checked.loaded_files().partition(|f| f.test);
        let flagged: Vec<&str> = test
            .iter()
            .map(|file| checked.source(file.id).path())
            .collect();
        assert_eq!(flagged, ["main_test.afk", "shared/commits_test.afk"]);
        let last_package = package.iter().map(|file| file.id).max();
        let first_test = test.iter().map(|file| file.id).min();
        assert!(
            last_package < first_test,
            "a test file is read after every package file"
        );
    }
}

#[test]
fn the_imports_of_a_test_file_load_their_packages_and_those_packages_test_files() {
    // Only a test imports `extra`, so a load that reads no test never loads it; one that does
    // loads it as any import does, with its own test file.
    let dir = tree(&[
        ("daemon.afk", "\n"),
        (
            "daemon_test.afk",
            "import \"extra\"\n\ntest \"reads extra\" {\n  _ = extra.TWO\n}\n",
        ),
        ("extra/extra.afk", "TWO :: 2\n"),
        ("extra/extra_test.afk", "test \"two\" {\n  _ = TWO\n}\n"),
    ]);
    assert_eq!(packages(&load_tests(&dir, Tests::Skip)), ["main"]);
    let checked = load_tests(&dir, Tests::Check);
    assert_eq!(checked.render_diagnostics(), "");
    assert_eq!(packages(&checked), ["extra", "main"]);
    assert_eq!(
        files(&checked, &checked.packages["extra"]),
        ["extra/extra.afk", "extra/extra_test.afk"]
    );
}

#[test]
fn a_directory_holding_only_a_test_file_is_not_a_package() {
    let dir = tree(&[
        ("daemon.afk", "import \"only\"\n"),
        ("only/x_test.afk", COMMITS_TEST),
    ]);
    for tests in [Tests::Skip, Tests::Check] {
        let rendered = load_tests(&dir, tests).render_diagnostics();
        assert!(
            rendered.contains("\"only/\" holds no .afk file, so it is not a package"),
            "{rendered}"
        );
    }
}

#[test]
fn a_test_file_declares_only_tests_procs_and_constants() {
    // Each refused declaration is reported at its name, `main` included, and the file's procs
    // and constants are its own.
    let src = "import \"afkd\"; import \"svc:manual\"; import \"ai:claude\"\n\n\
        LIMIT :: 72\n\n\
        helper :: proc() -> int {\n  return LIMIT\n}\n\n\
        main :: proc() {\n}\n\n\
        job :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ echo 日本\n  }\n}\n\n\
        coder :: agent(claude) {\n}\n\n\
        Row :: struct { name: str }\n\n\
        Mode :: enum { Fast, Slow }\n\n\
        Shape :: struct { width: int }\n\n\
        Words :: list[str]\n\n\
        WIDE :: Shape {\n  width 3\n}\n\n\
        daemon {\n}\n";
    let dir = tree(&[("daemon.afk", "\n"), ("daemon_test.afk", src)]);
    let program = load_tests(&dir, Tests::Check);
    let rendered = program.render_diagnostics();
    let heading = "error: a test file declares only tests, procs and constants\n";
    let refused = [
        ("main", "a test file's procs help its tests; rename main"),
        ("job", "move job into a file of the package"),
        ("coder", "move coder into a file of the package"),
        ("Row", "move Row into a file of the package"),
        ("Mode", "move Mode into a file of the package"),
        ("Shape", "move Shape into a file of the package"),
        ("Words", "move Words into a file of the package"),
        ("WIDE", "move WIDE into a file of the package"),
    ];
    for (name, hint) in refused {
        let line = src
            .lines()
            .position(|line| line.starts_with(&format!("{name} ::")))
            .expect("the file declares it")
            + 1;
        let at = format!("daemon_test.afk:{line}:1: {heading}");
        assert!(rendered.contains(&at), "{name}:\n{rendered}");
        assert!(
            rendered.contains(&format!("hint: {hint}\n")),
            "{name}:\n{rendered}"
        );
    }
    let line = src
        .lines()
        .position(|line| line.starts_with("daemon "))
        .expect("the file holds a daemon block")
        + 1;
    let at = format!("daemon_test.afk:{line}:1: {heading}");
    assert!(rendered.contains(&at), "daemon:\n{rendered}");
    assert_eq!(
        rendered.matches(": error: ").count(),
        refused.len() + 1,
        "{rendered}"
    );
}
