//! The package loader over real directory trees (lang-v2 §3, §16.6, §17.1): the scan,
//! the §18.2 "Packages" errors and the unreachable-package warning, per-file imports,
//! conf packs, `daemon` blocks and companion config files, each as the full §18.1 text
//! a user reads, so every caret on a `package` or `import` line is pinned.

use std::fs;
use std::path::Path;

use afkd_lang::{
    load, InstalledPlugin, LoadOptions, LoadedPackage, PackageOrigin, PluginShape, Program,
};
use tempfile::TempDir;

/// A `.afkd` file that is an error wherever it is scanned.
const BROKEN: &str = "this is not a package\n";

/// A config directory holding `files`, each a `/`-separated path and its text.
fn tree(files: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::tempdir().expect("a temp dir");
    for (path, text) in files {
        write(&dir.path().join(path), text);
    }
    dir
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Plugin `name` installed under `dir`'s `plugins/`.
fn plugin(dir: &TempDir, name: &str, shape: PluginShape) -> InstalledPlugin {
    InstalledPlugin {
        name: name.into(),
        dir: dir.path().join("plugins").join(name),
        shape,
    }
}

/// Loads `dir`'s `daemon.afkd`.
fn load_tree(dir: &TempDir, installed: &[InstalledPlugin]) -> Program {
    let opts = LoadOptions {
        installed,
        runs_dir: None,
    };
    load(&dir.path().join("daemon.afkd"), &opts)
}

#[track_caller]
fn assert_rendered(dir: &TempDir, installed: &[InstalledPlugin], expected: &str) {
    assert_eq!(load_tree(dir, installed).render_diagnostics(), expected);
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

#[test]
fn the_selfdev_fixture_loads_clean() {
    // §24's three-package tree, read in place.
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/selfdev/daemon.afkd");
    let kanban = InstalledPlugin {
        name: "@test/kanban".into(),
        dir: "/nonexistent/plugins/@test/kanban".into(),
        shape: PluginShape::Provider,
    };
    let installed = [kanban];
    let opts = LoadOptions {
        installed: &installed,
        runs_dir: None,
    };
    let program = load(&entry, &opts);
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(packages(&program), ["main", "selfdev", "shared"]);

    let selfdev = &program.packages["selfdev"];
    assert_eq!(selfdev.origin, PackageOrigin::Tree);
    assert_eq!(files(&program, selfdev), ["selfdev/selfdev.afkd"]);
    let imports = &selfdev.files[0].imports;
    let names: Vec<&str> = imports.packages.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["shared"]);
    let names: Vec<&str> = imports.plugins.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["@test/kanban"]);
    assert_eq!(files(&program, &program.packages["main"]), ["daemon.afkd"]);
    assert_eq!(
        files(&program, &program.packages["shared"]),
        ["shared/queues.afkd"]
    );

    // Without the plugin installed, its import is the one error.
    let program = load(&entry, &LoadOptions::default());
    assert_eq!(
        program.render_diagnostics(),
        r#"selfdev/selfdev.afkd:8:1: error: plugin "@test/kanban" is not installed
import "@test/kanban"
^^^^^^^^^^^^^^^^^^^^^
  hint: `afkd plugins` lists what is installed; `afkd install <source>` adds a plugin
"#
    );
}

#[test]
fn a_file_without_a_package_line() {
    let dir = tree(&[
        ("daemon.afkd", "package main\nimport \"apps\"\n"),
        ("limits.afkd", "limit :: 3\n"),
        ("apps/agents.afkd", "package apps\n"),
        (
            "apps/board.afkd",
            "// the board's agents\n\nboard :: agent(claude) { model \"opus\" }\n",
        ),
        ("apps/number.afkd", "package 3\nx :: (\n"),
        ("apps/empty.afkd", ""),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"limits.afkd:1:1: error: missing `package` line
limit :: 3
^^^^^
  hint: every config file begins with `package <name>`
apps/board.afkd:3:1: error: missing `package` line
board :: agent(claude) { model "opus" }
^^^^^
  hint: every config file begins with `package <name>`
apps/empty.afkd:1:1: error: missing `package` line

^
  hint: every config file begins with `package <name>`
apps/number.afkd:1:9: error: expected the package name, found `3`
package 3
        ^
"#,
    );
    // None of them joins a package.
    let program = load_tree(&dir, &[]);
    assert_eq!(files(&program, &program.packages["main"]), ["daemon.afkd"]);
    assert_eq!(
        files(&program, &program.packages["apps"]),
        ["apps/agents.afkd"]
    );
}

#[test]
fn two_packages_in_one_directory() {
    let dir = tree(&[
        (
            "daemon.afkd",
            "// daemon.afkd\npackage main\nimport \"apps\"\n",
        ),
        ("board.afkd", "package board\n"),
        ("apps/agents.afkd", "package apps\n"),
        ("apps/board.afkd", "package board\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"board.afkd:1:1: error: two packages in one directory
package board
^^^^^^^^^^^^^
  note: this directory is package main (daemon.afkd:2)
  hint: one directory holds one package: declare `package main`, or move this file into a directory of its own
apps/board.afkd:1:1: error: two packages in one directory
package board
^^^^^^^^^^^^^
  note: this directory is package apps (apps/agents.afkd:1)
  hint: one directory holds one package: declare `package apps`, or move this file into a directory of its own
"#,
    );
}

#[test]
fn a_stray_copy_names_both_directories() {
    for stray in ["old", "旧 copy é"] {
        let dir = tree(&[
            ("daemon.afkd", "package main\nimport \"apps\"\n"),
            (
                "apps/selfdev.afkd",
                "// apps/selfdev.afkd\npackage apps\n\nPROMPTS :: \"docs/agents\"\n",
            ),
            (
                &format!("{stray}/daemon.afkd"),
                "package apps\nPROMPTS :: \"old\"\n",
            ),
        ]);
        assert_rendered(
            &dir,
            &[],
            &format!(
                r#"{stray}/daemon.afkd:1:1: error: package "apps" is in two directories: apps/ and {stray}/
package apps
^^^^^^^^^^^^
  note: apps/ declares it first (apps/selfdev.afkd:2)
  hint: a package is one directory: rename this one, or delete the stray copy
"#
            ),
        );
        // The stray copy does not merge in.
        let program = load_tree(&dir, &[]);
        assert_eq!(
            files(&program, &program.packages["apps"]),
            ["apps/selfdev.afkd"]
        );
    }
}

#[test]
fn main_only_in_the_entry_directory() {
    let dir = tree(&[
        ("daemon.afkd", "package main\n"),
        ("apps/selfdev.afkd", "package main\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"apps/selfdev.afkd:1:1: error: `package main` belongs only in the entry file's directory
package main
^^^^^^^^^^^^
  note: the entry file is daemon.afkd
  hint: give this directory's files a package name of their own
"#,
    );
    let program = load_tree(&dir, &[]);
    assert_eq!(files(&program, &program.packages["main"]), ["daemon.afkd"]);

    let dir = tree(&[("daemon.afkd", "package apps\n")]);
    assert_rendered(
        &dir,
        &[],
        r#"daemon.afkd:1:1: error: the entry file must declare `package main`
package apps
^^^^^^^^^^^^
  hint: write `package main`, and give other packages a directory of their own
"#,
    );
    assert_eq!(packages(&load_tree(&dir, &[])), ["main"]);
}

#[test]
fn an_unknown_import_lists_the_found_packages() {
    let dir = tree(&[
        (
            "daemon.afkd",
            "package main\nimport \"apps\"\nimport \"shard\"\n",
        ),
        ("apps/selfdev.afkd", "package apps\nimport \"shared\"\n"),
        ("shared/queues.afkd", "package shared\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"daemon.afkd:3:1: error: unknown package "shard"
import "shard"
^^^^^^^^^^^^^^
  hint: the scan found: apps, shared
"#,
    );

    let dir = tree(&[("daemon.afkd", "package main\n\nimport \"shared\"\n")]);
    assert_rendered(
        &dir,
        &[],
        r#"daemon.afkd:3:1: error: unknown package "shared"
import "shared"
^^^^^^^^^^^^^^^
  hint: the scan found no packages besides main
"#,
    );
}

#[test]
fn import_cycles_name_the_chain() {
    let dir = tree(&[
        ("daemon.afkd", "package main\nimport \"apps\"\n"),
        ("apps/selfdev.afkd", "package apps\nimport \"shared\"\n"),
        ("shared/queues.afkd", "package shared\nimport \"hooks\"\n"),
        ("hooks/hooks.afkd", "package hooks\nimport \"apps\"\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"hooks/hooks.afkd:2:1: error: import cycle: apps -> shared -> hooks -> apps
import "apps"
^^^^^^^^^^^^^
  hint: move what the packages share into one that each of them imports
"#,
    );
    // Every package on the cycle still loads, so its own errors are reported.
    assert_eq!(
        packages(&load_tree(&dir, &[])),
        ["apps", "hooks", "main", "shared"]
    );

    let dir = tree(&[
        ("daemon.afkd", "package main\nimport \"apps\"\n"),
        ("apps/selfdev.afkd", "package apps\nimport \"apps\"\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"apps/selfdev.afkd:2:1: error: import cycle: apps -> apps
import "apps"
^^^^^^^^^^^^^
  hint: a package sees its own names without importing itself
"#,
    );
}

#[test]
fn main_cannot_be_imported() {
    let dir = tree(&[
        ("daemon.afkd", "package main\nimport \"apps\"\n"),
        ("apps/selfdev.afkd", "package apps\nimport \"main\"\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"apps/selfdev.afkd:2:1: error: `main` cannot be imported
import "main"
^^^^^^^^^^^^^
  hint: package main is the entry file's directory; move what others need into a package of its own
"#,
    );
}

#[test]
fn unreachable_packages_warn_and_do_not_load() {
    let dir = tree(&[
        ("daemon.afkd", "package main\n"),
        (
            "old/selfdev.afkd",
            "// the v1 pipeline, kept for reference\npackage old\nimport \"older\"\n\nbroken :: (\n",
        ),
        ("older/queues.afkd", "package older\n"),
    ]);
    let program = load_tree(&dir, &[]);
    assert_eq!(
        program.render_diagnostics(),
        r#"old/selfdev.afkd:2:1: warning: package "old" is not reachable from package main, so it is not loaded
package old
^^^^^^^^^^^
  hint: import it from main or from a package main reaches, or delete it
older/queues.afkd:1:1: warning: package "older" is not reachable from package main, so it is not loaded
package older
^^^^^^^^^^^^^
  hint: import it from main or from a package main reaches, or delete it
"#
    );
    assert!(!program.has_errors());
    assert_eq!(packages(&program), ["main"]);
}

#[test]
fn imports_are_per_file() {
    let dir = tree(&[
        ("daemon.afkd", "package main\nimport \"apps\"\n"),
        (
            "apps/agents.afkd",
            "package apps\n\nimport \"shared\"\nimport \"@test/kanban\" as board\n",
        ),
        (
            "apps/services.afkd",
            "package apps\nimport \"@acme/kanban\"\n",
        ),
        ("shared/queues.afkd", "package shared\n"),
    ]);
    let installed = [
        plugin(&dir, "@test/kanban", PluginShape::Provider),
        plugin(&dir, "@acme/kanban", PluginShape::Provider),
    ];
    let program = load_tree(&dir, &installed);
    assert_eq!(program.render_diagnostics(), "");

    let apps = &program.packages["apps"].files;
    let packages_of = |file: usize| -> Vec<&str> {
        let imports = &apps[file].imports.packages;
        imports.iter().map(|i| i.name.as_str()).collect()
    };
    let plugins_of = |file: usize| -> Vec<(&str, Option<&str>)> {
        let imports = &apps[file].imports.plugins;
        imports
            .iter()
            .map(|i| (i.name.as_str(), i.alias.as_ref().map(|a| a.name.as_str())))
            .collect()
    };
    assert_eq!(packages_of(0), ["shared"]);
    assert_eq!(plugins_of(0), [("@test/kanban", Some("board"))]);
    assert!(packages_of(1).is_empty());
    assert_eq!(plugins_of(1), [("@acme/kanban", None)]);
    // Each import's span is its whole line.
    let agents = &program.packages["apps"].files[0];
    let source = program.source(agents.id);
    let span = agents.imports.plugins[0].span;
    assert_eq!(
        &source.text()[span.start..span.end],
        "import \"@test/kanban\" as board"
    );
}

#[test]
fn a_companion_cannot_be_imported() {
    let dir = tree(&[("daemon.afkd", "package main\nimport \"@examples/web_ui\"\n")]);
    let installed = [plugin(&dir, "@examples/web_ui", PluginShape::Companion)];
    assert_rendered(
        &dir,
        &installed,
        r#"daemon.afkd:2:1: error: companion plugin "@examples/web_ui" cannot be imported
import "@examples/web_ui"
^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: a companion runs whenever it is installed; its settings live in plugins/@examples/web_ui.afkd
"#,
    );
}

#[test]
fn a_conf_pack_loads_through_its_import() {
    let pack = [
        (
            "plugins/@local/notes/agents.afkd",
            "package notes\n\ntriage :: agent(claude) { model \"opus\" }\n",
        ),
        ("plugins/@local/notes/services.afkd", "package notes\n"),
        (
            "plugins/@local/notes/afkd-plugin.toml",
            "shape = \"conf-pack\"\n",
        ),
        ("plugins/@local/notes/.draft.afkd", BROKEN),
        ("plugins/@local/notes/old/services.afkd", BROKEN),
        ("plugins/@local/notes/drafts.afkd/services.afkd", BROKEN),
    ];
    let mut files_ = vec![("daemon.afkd", "package main\n\nimport \"@local/notes\"\n")];
    files_.extend(pack);
    let dir = tree(&files_);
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
    assert_eq!(
        files(&program, notes),
        [
            "plugins/@local/notes/agents.afkd",
            "plugins/@local/notes/services.afkd"
        ]
    );

    // Not imported, the pack is never read, broken files and all.
    let dir = tree(&[
        ("daemon.afkd", "package main\n"),
        (
            "plugins/@local/notes/agents.afkd",
            "package notes\nx :: (\n",
        ),
        ("plugins/@local/notes/services.afkd", BROKEN),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    let program = load_tree(&dir, &installed);
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(packages(&program), ["main"]);
}

#[test]
fn a_conf_pack_file_declaring_another_package() {
    let dir = tree(&[
        ("daemon.afkd", "package main\nimport \"@local/notes\"\n"),
        ("plugins/@local/notes/agents.afkd", "package notes\n"),
        (
            "plugins/@local/notes/board.afkd",
            "// the board\npackage board\n",
        ),
        ("plugins/@local/notes/queues.afkd", "queue :: 1\n"),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    assert_rendered(
        &dir,
        &installed,
        r#"plugins/@local/notes/board.afkd:2:1: error: a file of conf pack "@local/notes" declares package "board"
package board
^^^^^^^^^^^^^
  hint: each file of the pack declares `package notes`, its leaf
plugins/@local/notes/queues.afkd:1:1: error: missing `package` line
queue :: 1
^^^^^
  hint: every config file begins with `package <name>`
"#,
    );
}

#[test]
fn a_conf_pack_sharing_a_package_name() {
    let dir = tree(&[
        (
            "daemon.afkd",
            "package main\nimport \"notes\"\nimport \"@local/notes\"\n",
        ),
        ("notes/notes.afkd", "package notes\n"),
        ("plugins/@local/notes/agents.afkd", BROKEN),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    assert_rendered(
        &dir,
        &installed,
        r#"daemon.afkd:3:1: error: package "notes" is in two directories: notes/ and plugins/@local/notes/
import "@local/notes"
^^^^^^^^^^^^^^^^^^^^^
  note: "@local/notes" is a conf pack, and its files declare package notes
  hint: rename the tree's package; a conf pack's package is its leaf
"#,
    );

    // Two packs with one leaf: the second import is refused, and only once.
    let dir = tree(&[
        (
            "daemon.afkd",
            "package main\nimport \"@local/notes\"\nimport \"@acme/notes\"\n",
        ),
        ("more.afkd", "package main\nimport \"@acme/notes\"\n"),
        ("plugins/@local/notes/agents.afkd", "package notes\n"),
        ("plugins/@acme/notes/agents.afkd", BROKEN),
    ]);
    let installed = [
        plugin(&dir, "@local/notes", PluginShape::ConfPack),
        plugin(&dir, "@acme/notes", PluginShape::ConfPack),
    ];
    assert_rendered(
        &dir,
        &installed,
        r#"daemon.afkd:3:1: error: package "notes" is in two directories: plugins/@local/notes/ and plugins/@acme/notes/
import "@acme/notes"
^^^^^^^^^^^^^^^^^^^^
  note: "@acme/notes" is a conf pack, and its files declare package notes
  hint: two conf packs sharing a leaf cannot both be imported
"#,
    );
}

#[test]
fn a_conf_pack_import_can_close_a_cycle() {
    let dir = tree(&[
        ("daemon.afkd", "package main\nimport \"apps\"\n"),
        (
            "apps/selfdev.afkd",
            "package apps\nimport \"@local/notes\"\n",
        ),
        (
            "plugins/@local/notes/agents.afkd",
            "package notes\nimport \"apps\"\n",
        ),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    assert_rendered(
        &dir,
        &installed,
        r#"plugins/@local/notes/agents.afkd:2:1: error: import cycle: apps -> @local/notes -> apps
import "apps"
^^^^^^^^^^^^^
  hint: move what the packages share into one that each of them imports
"#,
    );

    // Imported first from main, the pack is the node the cycle closes on.
    let dir = tree(&[
        ("daemon.afkd", "package main\nimport \"@local/notes\"\n"),
        (
            "apps/selfdev.afkd",
            "package apps\nimport \"@local/notes\"\n",
        ),
        (
            "plugins/@local/notes/agents.afkd",
            "package notes\nimport \"apps\"\n",
        ),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    assert_rendered(
        &dir,
        &installed,
        r#"apps/selfdev.afkd:2:1: error: import cycle: @local/notes -> apps -> @local/notes
import "@local/notes"
^^^^^^^^^^^^^^^^^^^^^
  hint: move what the packages share into one that each of them imports
"#,
    );
}

#[test]
fn the_scan_skips() {
    let dir = tree(&[
        ("daemon.afkd", ""),
        (".scratch.afkd", BROKEN),
        (".git/config.afkd", BROKEN),
        ("notes.txt", BROKEN),
        // Only `.afkd` files are scanned: a v1-spelled file beside them is not read.
        ("stale.conf", BROKEN),
        ("sub/old.conf", BROKEN),
        ("plugins/@local/notes/agents.afkd", BROKEN),
        ("plugins/@examples/web_ui.afkd", BROKEN),
        ("top.afkd", "endpoint \"orion:8788\"\ncolor    truecolor\n"),
        ("runs/afkd.develop/260928-145612/copy.afkd", BROKEN),
        ("state/runs/copy.afkd", BROKEN),
        // Only the root's `top.afkd` and `plugins/` are skipped.
        ("sub/top.afkd", "package sub\n"),
        ("sub/plugins/hooks.afkd", "package hooks\n"),
    ]);
    let root = dir.path();
    // The entry file's `daemon` block names a second runs directory.
    let state_runs = root.join("state/runs");
    write(
        &root.join("daemon.afkd"),
        &format!(
            "package main\n\ndaemon {{\n  runs_dir \"{}\"\n}}\n",
            state_runs.display()
        ),
    );
    let outside = tempfile::tempdir().unwrap();
    write(&outside.path().join("linked/copy.afkd"), BROKEN);
    write(&outside.path().join("extra.afkd"), "package main\nX :: 1\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(outside.path().join("linked"), root.join("linked")).unwrap();
        symlink(outside.path().join("extra.afkd"), root.join("extra.afkd")).unwrap();
    }

    let runs = root.join("runs");
    let opts = LoadOptions {
        installed: &[],
        runs_dir: Some(&runs),
    };
    let program = load(&root.join("daemon.afkd"), &opts);
    assert_eq!(
        program.render_diagnostics(),
        r#"sub/top.afkd:1:1: warning: package "sub" is not reachable from package main, so it is not loaded
package sub
^^^^^^^^^^^
  hint: import it from main or from a package main reaches, or delete it
sub/plugins/hooks.afkd:1:1: warning: package "hooks" is not reachable from package main, so it is not loaded
package hooks
^^^^^^^^^^^^^
  hint: import it from main or from a package main reaches, or delete it
plugins/@examples/web_ui.afkd:1:1: warning: no plugin @examples/web_ui is installed, so this file is ignored

^
  hint: install the plugin, or delete the file
"#
    );
    // A file symlink is followed.
    #[cfg(unix)]
    assert_eq!(
        files(&program, &program.packages["main"]),
        ["daemon.afkd", "extra.afkd"]
    );

    // Without the caller's runs directory, the one under the root is scanned.
    let program = load(&root.join("daemon.afkd"), &LoadOptions::default());
    assert!(program.render_diagnostics().starts_with(
        "runs/afkd.develop/260928-145612/copy.afkd:1:1: error: missing `package` line\n"
    ));
}

#[test]
fn a_daemon_runs_dir_is_skipped_whichever_root_file_sets_it() {
    // `settings.afkd` sorts after `runs/`, so the skip must wait for every root file.
    let dir = tree(&[
        ("daemon.afkd", "package main\n"),
        ("runs/afkd.develop/260928-145612/copy.afkd", BROKEN),
    ]);
    let root = dir.path();
    write(
        &root.join("settings.afkd"),
        &format!(
            "package main\n\ndaemon {{\n  runs_dir \"{}\"\n}}\n",
            root.join("runs").display()
        ),
    );
    let program = load(&root.join("daemon.afkd"), &LoadOptions::default());
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(
        files(&program, &program.packages["main"]),
        ["daemon.afkd", "settings.afkd"]
    );
}

#[test]
fn daemon_blocks() {
    let dir = tree(&[
        (
            "daemon.afkd",
            "package main\nimport \"apps\"\n\ndaemon {\n  listen   \"0.0.0.0:8788\"\n  password env.AFKD_PASSWORD\n}\n",
        ),
        ("bind.afkd", "package main\n\ndaemon { runs_dir \"/srv/afkd/runs\" }\n"),
        ("apps/selfdev.afkd", "package apps\ndaemon { }\n"),
        ("old/selfdev.afkd", "package old\ndaemon { }\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"bind.afkd:3:1: error: only one `daemon` block
daemon { runs_dir "/srv/afkd/runs" }
^^^^^^
  note: the first is here (daemon.afkd:4)
  hint: merge their settings into one block
apps/selfdev.afkd:2:1: error: a `daemon` block belongs in package main
daemon { }
^^^^^^
  hint: move it into a file of the entry file's directory
old/selfdev.afkd:1:1: warning: package "old" is not reachable from package main, so it is not loaded
package old
^^^^^^^^^^^
  hint: import it from main or from a package main reaches, or delete it
"#,
    );
}

#[test]
fn companion_config_files_load() {
    let dir = tree(&[
        ("daemon.afkd", "package main\n"),
        // §16.4's example.
        (
            "plugins/@examples/web_ui.afkd",
            "// ~/.config/afkd/plugins/@examples/web_ui.afkd\nport  8080\ntheme dark\ntoken env.WEB_UI_TOKEN\n",
        ),
        ("plugins/@examples/web_ui/afkd-plugin.toml", "shape = \"companion\"\n"),
        ("plugins/@local/notifier.afkd", "package notifier\nchannel \"#ops\"\n"),
        // A provider has no config file of its own here, so it is not read.
        ("plugins/@test/kanban.afkd", BROKEN),
    ]);
    let installed = [
        plugin(&dir, "@examples/web_ui", PluginShape::Companion),
        plugin(&dir, "@local/notifier", PluginShape::Companion),
        plugin(&dir, "@local/pager", PluginShape::Companion),
        plugin(&dir, "@test/kanban", PluginShape::Provider),
    ];
    let program = load_tree(&dir, &installed);
    // A provider reads no config file, so its file is ignored with a warning (§16.4).
    assert_eq!(
        program.render_diagnostics(),
        r#"plugins/@local/notifier.afkd:1:1: error: a settings file has no `package` line
package notifier
^^^^^^^
  hint: `top.afkd` and plugin config files hold settings only
plugins/@test/kanban.afkd:1:1: warning: @test/kanban is a provider plugin, which reads no config file, so this file is ignored

^
  hint: its settings go in the services and agents of its kinds
"#
    );
    // `@local/pager` has no file, so it runs on its manifest's defaults.
    let configs: Vec<&str> = program.plugin_configs.keys().map(String::as_str).collect();
    assert_eq!(configs, ["@examples/web_ui", "@local/notifier"]);
    let web_ui = &program.plugin_configs["@examples/web_ui"];
    assert!(web_ui.diagnostics.is_empty());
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
fn leftover_conf_settings_files_warn() {
    let dir = tree(&[
        ("daemon.afkd", "package main\n"),
        (
            "top.conf",
            "// 監視 dashboard, left from before v2 took .afkd\nendpoint \"orion:8788\"\ncolor    truecolor\n",
        ),
        // Only the root's is the client file; this one is a package file's name.
        ("sub/top.conf", BROKEN),
        (
            "plugins/@examples/web_ui.afkd",
            "port  8080\ntheme \"ダーク\"\n",
        ),
        ("plugins/@examples/web_ui/afkd-plugin.toml", "shape = \"companion\"\n"),
        ("plugins/@examples/web_ui.conf", "port  9090\ntheme light\n"),
        ("plugins/@nobody/gone.conf", BROKEN),
    ]);
    let installed = [plugin(&dir, "@examples/web_ui", PluginShape::Companion)];
    let program = load_tree(&dir, &installed);
    assert_eq!(
        program.render_diagnostics(),
        r#"top.conf:1:1: warning: the client file is top.afkd, so this file is ignored

^
  hint: rename it to top.afkd
plugins/@examples/web_ui.conf:1:1: warning: a plugin's settings file is plugins/@examples/web_ui.afkd, so this file is ignored

^
  hint: rename it to plugins/@examples/web_ui.afkd
plugins/@nobody/gone.conf:1:1: warning: a plugin's settings file is plugins/@nobody/gone.afkd, so this file is ignored

^
  hint: rename it to plugins/@nobody/gone.afkd
"#
    );
    // The companion's settings come from its `.afkd` file alone.
    let web_ui = &program.plugin_configs["@examples/web_ui"];
    let port = &web_ui.body.settings[0];
    assert_eq!(port.key.name, "port");
    let source = program.source(web_ui.file.expect("read into the program"));
    assert_eq!(source.path(), "plugins/@examples/web_ui.afkd");
}

#[test]
fn unreadable_files_are_errors() {
    let dir = tree(&[
        ("daemon.afkd", "package main\nimport \"apps\"\n"),
        ("apps/selfdev.afkd", "package apps\n"),
    ]);
    fs::write(
        dir.path().join("apps/latin1.afkd"),
        b"package apps\n// caf\xe9\n",
    )
    .unwrap();
    assert_rendered(
        &dir,
        &[],
        r#"apps/latin1.afkd:1:1: error: the file is not UTF-8 text

^
"#,
    );

    // A missing entry file loads an empty `main` and stops there.
    let empty = tempfile::tempdir().unwrap();
    let program = load_tree(&empty, &[]);
    assert!(program
        .render_diagnostics()
        .starts_with("daemon.afkd:1:1: error: cannot read the file: No such file or directory"));
    assert_eq!(packages(&program), ["main"]);
    assert!(program.packages["main"].files.is_empty());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = dir.path().join("locked");
        write(&locked.join("x.afkd"), BROKEN);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it anyway; the check only means something without that.
        if fs::read_dir(&locked).is_err() {
            let rendered = load_tree(&dir, &[]).render_diagnostics();
            assert!(
                rendered
                    .contains("locked/:1:1: error: cannot read the directory: Permission denied"),
                "{rendered}"
            );
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    }
}
