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

/// A `.conf` file that is an error wherever it is scanned.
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

/// Loads `dir`'s `afkd.conf`.
fn load_tree(dir: &TempDir, installed: &[InstalledPlugin]) -> Program {
    let opts = LoadOptions {
        installed,
        runs_dir: None,
    };
    load(&dir.path().join("afkd.conf"), &opts)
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
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/selfdev/afkd.conf");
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
    assert_eq!(packages(&program), ["afkd", "main", "shared"]);

    let afkd = &program.packages["afkd"];
    assert_eq!(afkd.origin, PackageOrigin::Tree);
    assert_eq!(files(&program, afkd), ["afkd/selfdev.conf"]);
    let imports = &afkd.files[0].imports;
    let names: Vec<&str> = imports.packages.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["shared"]);
    let names: Vec<&str> = imports.plugins.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["@test/kanban"]);
    assert_eq!(files(&program, &program.packages["main"]), ["afkd.conf"]);
    assert_eq!(
        files(&program, &program.packages["shared"]),
        ["shared/queues.conf"]
    );

    // Without the plugin installed, its import is the one error.
    let program = load(&entry, &LoadOptions::default());
    assert_eq!(
        program.render_diagnostics(),
        r#"afkd/selfdev.conf:8:1: error: plugin "@test/kanban" is not installed
import "@test/kanban"
^^^^^^^^^^^^^^^^^^^^^
  hint: `afkd plugins` lists what is installed; `afkd install <source>` adds a plugin
"#
    );
}

#[test]
fn a_file_without_a_package_line() {
    let dir = tree(&[
        ("afkd.conf", "package main\nimport \"afkd\"\n"),
        ("limits.conf", "limit :: 3\n"),
        ("afkd/agents.conf", "package afkd\n"),
        (
            "afkd/board.conf",
            "// the board's agents\n\nboard :: agent(claude) { model \"opus\" }\n",
        ),
        ("afkd/number.conf", "package 3\nx :: (\n"),
        ("afkd/empty.conf", ""),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"limits.conf:1:1: error: missing `package` line
limit :: 3
^^^^^
  hint: every config file begins with `package <name>`
afkd/board.conf:3:1: error: missing `package` line
board :: agent(claude) { model "opus" }
^^^^^
  hint: every config file begins with `package <name>`
afkd/empty.conf:1:1: error: missing `package` line

^
  hint: every config file begins with `package <name>`
afkd/number.conf:1:9: error: expected the package name, found `3`
package 3
        ^
"#,
    );
    // None of them joins a package.
    let program = load_tree(&dir, &[]);
    assert_eq!(files(&program, &program.packages["main"]), ["afkd.conf"]);
    assert_eq!(
        files(&program, &program.packages["afkd"]),
        ["afkd/agents.conf"]
    );
}

#[test]
fn two_packages_in_one_directory() {
    let dir = tree(&[
        ("afkd.conf", "// afkd.conf\npackage main\nimport \"afkd\"\n"),
        ("board.conf", "package board\n"),
        ("afkd/agents.conf", "package afkd\n"),
        ("afkd/board.conf", "package board\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"board.conf:1:1: error: two packages in one directory
package board
^^^^^^^^^^^^^
  note: this directory is package main (afkd.conf:2)
  hint: one directory holds one package: declare `package main`, or move this file into a directory of its own
afkd/board.conf:1:1: error: two packages in one directory
package board
^^^^^^^^^^^^^
  note: this directory is package afkd (afkd/agents.conf:1)
  hint: one directory holds one package: declare `package afkd`, or move this file into a directory of its own
"#,
    );
}

#[test]
fn a_stray_copy_names_both_directories() {
    for stray in ["old", "旧 copy é"] {
        let dir = tree(&[
            ("afkd.conf", "package main\nimport \"afkd\"\n"),
            (
                "afkd/selfdev.conf",
                "// afkd/selfdev.conf\npackage afkd\n\nPROMPTS :: \"docs/agents\"\n",
            ),
            (
                &format!("{stray}/afkd.conf"),
                "package afkd\nPROMPTS :: \"old\"\n",
            ),
        ]);
        assert_rendered(
            &dir,
            &[],
            &format!(
                r#"{stray}/afkd.conf:1:1: error: package "afkd" is in two directories: afkd/ and {stray}/
package afkd
^^^^^^^^^^^^
  note: afkd/ declares it first (afkd/selfdev.conf:2)
  hint: a package is one directory: rename this one, or delete the stray copy
"#
            ),
        );
        // The stray copy does not merge in.
        let program = load_tree(&dir, &[]);
        assert_eq!(
            files(&program, &program.packages["afkd"]),
            ["afkd/selfdev.conf"]
        );
    }
}

#[test]
fn main_only_in_the_entry_directory() {
    let dir = tree(&[
        ("afkd.conf", "package main\n"),
        ("afkd/selfdev.conf", "package main\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"afkd/selfdev.conf:1:1: error: `package main` belongs only in the entry file's directory
package main
^^^^^^^^^^^^
  note: the entry file is afkd.conf
  hint: give this directory's files a package name of their own
"#,
    );
    let program = load_tree(&dir, &[]);
    assert_eq!(files(&program, &program.packages["main"]), ["afkd.conf"]);

    let dir = tree(&[("afkd.conf", "package afkd\n")]);
    assert_rendered(
        &dir,
        &[],
        r#"afkd.conf:1:1: error: the entry file must declare `package main`
package afkd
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
            "afkd.conf",
            "package main\nimport \"afkd\"\nimport \"shard\"\n",
        ),
        ("afkd/selfdev.conf", "package afkd\nimport \"shared\"\n"),
        ("shared/queues.conf", "package shared\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"afkd.conf:3:1: error: unknown package "shard"
import "shard"
^^^^^^^^^^^^^^
  hint: the scan found: afkd, shared
"#,
    );

    let dir = tree(&[("afkd.conf", "package main\n\nimport \"shared\"\n")]);
    assert_rendered(
        &dir,
        &[],
        r#"afkd.conf:3:1: error: unknown package "shared"
import "shared"
^^^^^^^^^^^^^^^
  hint: the scan found no packages besides main
"#,
    );
}

#[test]
fn import_cycles_name_the_chain() {
    let dir = tree(&[
        ("afkd.conf", "package main\nimport \"afkd\"\n"),
        ("afkd/selfdev.conf", "package afkd\nimport \"shared\"\n"),
        ("shared/queues.conf", "package shared\nimport \"hooks\"\n"),
        ("hooks/hooks.conf", "package hooks\nimport \"afkd\"\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"hooks/hooks.conf:2:1: error: import cycle: afkd -> shared -> hooks -> afkd
import "afkd"
^^^^^^^^^^^^^
  hint: move what the packages share into one that each of them imports
"#,
    );
    // Every package on the cycle still loads, so its own errors are reported.
    assert_eq!(
        packages(&load_tree(&dir, &[])),
        ["afkd", "hooks", "main", "shared"]
    );

    let dir = tree(&[
        ("afkd.conf", "package main\nimport \"afkd\"\n"),
        ("afkd/selfdev.conf", "package afkd\nimport \"afkd\"\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"afkd/selfdev.conf:2:1: error: import cycle: afkd -> afkd
import "afkd"
^^^^^^^^^^^^^
  hint: a package sees its own names without importing itself
"#,
    );
}

#[test]
fn main_cannot_be_imported() {
    let dir = tree(&[
        ("afkd.conf", "package main\nimport \"afkd\"\n"),
        ("afkd/selfdev.conf", "package afkd\nimport \"main\"\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"afkd/selfdev.conf:2:1: error: `main` cannot be imported
import "main"
^^^^^^^^^^^^^
  hint: package main is the entry file's directory; move what others need into a package of its own
"#,
    );
}

#[test]
fn unreachable_packages_warn_and_do_not_load() {
    let dir = tree(&[
        ("afkd.conf", "package main\n"),
        (
            "old/selfdev.conf",
            "// the v1 pipeline, kept for reference\npackage old\nimport \"older\"\n\nbroken :: (\n",
        ),
        ("older/queues.conf", "package older\n"),
    ]);
    let program = load_tree(&dir, &[]);
    assert_eq!(
        program.render_diagnostics(),
        r#"old/selfdev.conf:2:1: warning: package "old" is not reachable from package main, so it is not loaded
package old
^^^^^^^^^^^
  hint: import it from main or from a package main reaches, or delete it
older/queues.conf:1:1: warning: package "older" is not reachable from package main, so it is not loaded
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
        ("afkd.conf", "package main\nimport \"afkd\"\n"),
        (
            "afkd/agents.conf",
            "package afkd\n\nimport \"shared\"\nimport \"@test/kanban\" as board\n",
        ),
        (
            "afkd/services.conf",
            "package afkd\nimport \"@acme/kanban\"\n",
        ),
        ("shared/queues.conf", "package shared\n"),
    ]);
    let installed = [
        plugin(&dir, "@test/kanban", PluginShape::Provider),
        plugin(&dir, "@acme/kanban", PluginShape::Provider),
    ];
    let program = load_tree(&dir, &installed);
    assert_eq!(program.render_diagnostics(), "");

    let afkd = &program.packages["afkd"].files;
    let packages_of = |file: usize| -> Vec<&str> {
        let imports = &afkd[file].imports.packages;
        imports.iter().map(|i| i.name.as_str()).collect()
    };
    let plugins_of = |file: usize| -> Vec<(&str, Option<&str>)> {
        let imports = &afkd[file].imports.plugins;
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
    let agents = &program.packages["afkd"].files[0];
    let source = program.source(agents.id);
    let span = agents.imports.plugins[0].span;
    assert_eq!(
        &source.text()[span.start..span.end],
        "import \"@test/kanban\" as board"
    );
}

#[test]
fn a_companion_cannot_be_imported() {
    let dir = tree(&[("afkd.conf", "package main\nimport \"@examples/web_ui\"\n")]);
    let installed = [plugin(&dir, "@examples/web_ui", PluginShape::Companion)];
    assert_rendered(
        &dir,
        &installed,
        r#"afkd.conf:2:1: error: companion plugin "@examples/web_ui" cannot be imported
import "@examples/web_ui"
^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: a companion runs whenever it is installed; its settings live in plugins/@examples/web_ui.conf
"#,
    );
}

#[test]
fn a_conf_pack_loads_through_its_import() {
    let pack = [
        (
            "plugins/@local/notes/agents.conf",
            "package notes\n\ntriage :: agent(claude) { model \"opus\" }\n",
        ),
        ("plugins/@local/notes/services.conf", "package notes\n"),
        (
            "plugins/@local/notes/afkd-plugin.toml",
            "shape = \"conf-pack\"\n",
        ),
        ("plugins/@local/notes/.draft.conf", BROKEN),
        ("plugins/@local/notes/old/services.conf", BROKEN),
        ("plugins/@local/notes/drafts.conf/services.conf", BROKEN),
    ];
    let mut files_ = vec![("afkd.conf", "package main\n\nimport \"@local/notes\"\n")];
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
            "plugins/@local/notes/agents.conf",
            "plugins/@local/notes/services.conf"
        ]
    );

    // Not imported, the pack is never read, broken files and all.
    let dir = tree(&[
        ("afkd.conf", "package main\n"),
        (
            "plugins/@local/notes/agents.conf",
            "package notes\nx :: (\n",
        ),
        ("plugins/@local/notes/services.conf", BROKEN),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    let program = load_tree(&dir, &installed);
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(packages(&program), ["main"]);
}

#[test]
fn a_conf_pack_file_declaring_another_package() {
    let dir = tree(&[
        ("afkd.conf", "package main\nimport \"@local/notes\"\n"),
        ("plugins/@local/notes/agents.conf", "package notes\n"),
        (
            "plugins/@local/notes/board.conf",
            "// the board\npackage board\n",
        ),
        ("plugins/@local/notes/queues.conf", "queue :: 1\n"),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    assert_rendered(
        &dir,
        &installed,
        r#"plugins/@local/notes/board.conf:2:1: error: a file of conf pack "@local/notes" declares package "board"
package board
^^^^^^^^^^^^^
  hint: each file of the pack declares `package notes`, its leaf
plugins/@local/notes/queues.conf:1:1: error: missing `package` line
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
            "afkd.conf",
            "package main\nimport \"notes\"\nimport \"@local/notes\"\n",
        ),
        ("notes/notes.conf", "package notes\n"),
        ("plugins/@local/notes/agents.conf", BROKEN),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    assert_rendered(
        &dir,
        &installed,
        r#"afkd.conf:3:1: error: package "notes" is in two directories: notes/ and plugins/@local/notes/
import "@local/notes"
^^^^^^^^^^^^^^^^^^^^^
  note: "@local/notes" is a conf pack, and its files declare package notes
  hint: rename the tree's package; a conf pack's package is its leaf
"#,
    );

    // Two packs with one leaf: the second import is refused, and only once.
    let dir = tree(&[
        (
            "afkd.conf",
            "package main\nimport \"@local/notes\"\nimport \"@acme/notes\"\n",
        ),
        ("more.conf", "package main\nimport \"@acme/notes\"\n"),
        ("plugins/@local/notes/agents.conf", "package notes\n"),
        ("plugins/@acme/notes/agents.conf", BROKEN),
    ]);
    let installed = [
        plugin(&dir, "@local/notes", PluginShape::ConfPack),
        plugin(&dir, "@acme/notes", PluginShape::ConfPack),
    ];
    assert_rendered(
        &dir,
        &installed,
        r#"afkd.conf:3:1: error: package "notes" is in two directories: plugins/@local/notes/ and plugins/@acme/notes/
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
        ("afkd.conf", "package main\nimport \"afkd\"\n"),
        (
            "afkd/selfdev.conf",
            "package afkd\nimport \"@local/notes\"\n",
        ),
        (
            "plugins/@local/notes/agents.conf",
            "package notes\nimport \"afkd\"\n",
        ),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    assert_rendered(
        &dir,
        &installed,
        r#"plugins/@local/notes/agents.conf:2:1: error: import cycle: afkd -> @local/notes -> afkd
import "afkd"
^^^^^^^^^^^^^
  hint: move what the packages share into one that each of them imports
"#,
    );

    // Imported first from main, the pack is the node the cycle closes on.
    let dir = tree(&[
        ("afkd.conf", "package main\nimport \"@local/notes\"\n"),
        (
            "afkd/selfdev.conf",
            "package afkd\nimport \"@local/notes\"\n",
        ),
        (
            "plugins/@local/notes/agents.conf",
            "package notes\nimport \"afkd\"\n",
        ),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    assert_rendered(
        &dir,
        &installed,
        r#"afkd/selfdev.conf:2:1: error: import cycle: @local/notes -> afkd -> @local/notes
import "@local/notes"
^^^^^^^^^^^^^^^^^^^^^
  hint: move what the packages share into one that each of them imports
"#,
    );
}

#[test]
fn the_scan_skips() {
    let dir = tree(&[
        ("afkd.conf", ""),
        (".scratch.conf", BROKEN),
        (".git/config.conf", BROKEN),
        ("notes.txt", BROKEN),
        ("plugins/@local/notes/agents.conf", BROKEN),
        ("plugins/@examples/web_ui.conf", BROKEN),
        ("top.conf", "endpoint \"orion:8788\"\ncolor    truecolor\n"),
        ("runs/afkd.develop/260928-145612/copy.conf", BROKEN),
        ("state/runs/copy.conf", BROKEN),
        // Only the root's `top.conf` and `plugins/` are skipped.
        ("sub/top.conf", "package sub\n"),
        ("sub/plugins/hooks.conf", "package hooks\n"),
    ]);
    let root = dir.path();
    // The entry file's `daemon` block names a second runs directory.
    let state_runs = root.join("state/runs");
    write(
        &root.join("afkd.conf"),
        &format!(
            "package main\n\ndaemon {{\n  runs_dir \"{}\"\n}}\n",
            state_runs.display()
        ),
    );
    let outside = tempfile::tempdir().unwrap();
    write(&outside.path().join("linked/copy.conf"), BROKEN);
    write(&outside.path().join("extra.conf"), "package main\nX :: 1\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(outside.path().join("linked"), root.join("linked")).unwrap();
        symlink(outside.path().join("extra.conf"), root.join("extra.conf")).unwrap();
    }

    let runs = root.join("runs");
    let opts = LoadOptions {
        installed: &[],
        runs_dir: Some(&runs),
    };
    let program = load(&root.join("afkd.conf"), &opts);
    assert_eq!(
        program.render_diagnostics(),
        r#"sub/top.conf:1:1: warning: package "sub" is not reachable from package main, so it is not loaded
package sub
^^^^^^^^^^^
  hint: import it from main or from a package main reaches, or delete it
sub/plugins/hooks.conf:1:1: warning: package "hooks" is not reachable from package main, so it is not loaded
package hooks
^^^^^^^^^^^^^
  hint: import it from main or from a package main reaches, or delete it
plugins/@examples/web_ui.conf:1:1: warning: no plugin @examples/web_ui is installed, so this file is ignored

^
  hint: install the plugin, or delete the file
"#
    );
    // A file symlink is followed.
    #[cfg(unix)]
    assert_eq!(
        files(&program, &program.packages["main"]),
        ["afkd.conf", "extra.conf"]
    );

    // Without the caller's runs directory, the one under the root is scanned.
    let program = load(&root.join("afkd.conf"), &LoadOptions::default());
    assert!(program.render_diagnostics().starts_with(
        "runs/afkd.develop/260928-145612/copy.conf:1:1: error: missing `package` line\n"
    ));
}

#[test]
fn a_daemon_runs_dir_is_skipped_whichever_root_file_sets_it() {
    // `settings.conf` sorts after `runs/`, so the skip must wait for every root file.
    let dir = tree(&[
        ("afkd.conf", "package main\n"),
        ("runs/afkd.develop/260928-145612/copy.conf", BROKEN),
    ]);
    let root = dir.path();
    write(
        &root.join("settings.conf"),
        &format!(
            "package main\n\ndaemon {{\n  runs_dir \"{}\"\n}}\n",
            root.join("runs").display()
        ),
    );
    let program = load(&root.join("afkd.conf"), &LoadOptions::default());
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(
        files(&program, &program.packages["main"]),
        ["afkd.conf", "settings.conf"]
    );
}

#[test]
fn daemon_blocks() {
    let dir = tree(&[
        (
            "afkd.conf",
            "package main\nimport \"afkd\"\n\ndaemon {\n  listen   \"0.0.0.0:8788\"\n  password env.AFKD_PASSWORD\n}\n",
        ),
        ("bind.conf", "package main\n\ndaemon { runs_dir \"/srv/afkd/runs\" }\n"),
        ("afkd/selfdev.conf", "package afkd\ndaemon { }\n"),
        ("old/selfdev.conf", "package old\ndaemon { }\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"bind.conf:3:1: error: only one `daemon` block
daemon { runs_dir "/srv/afkd/runs" }
^^^^^^
  note: the first is here (afkd.conf:4)
  hint: merge their settings into one block
afkd/selfdev.conf:2:1: error: a `daemon` block belongs in package main
daemon { }
^^^^^^
  hint: move it into a file of the entry file's directory
old/selfdev.conf:1:1: warning: package "old" is not reachable from package main, so it is not loaded
package old
^^^^^^^^^^^
  hint: import it from main or from a package main reaches, or delete it
"#,
    );
}

#[test]
fn companion_config_files_load() {
    let dir = tree(&[
        ("afkd.conf", "package main\n"),
        // §16.4's example.
        (
            "plugins/@examples/web_ui.conf",
            "// ~/.config/afkd/plugins/@examples/web_ui.conf\nport  8080\ntheme dark\ntoken env.WEB_UI_TOKEN\n",
        ),
        ("plugins/@examples/web_ui/afkd-plugin.toml", "shape = \"companion\"\n"),
        ("plugins/@local/notifier.conf", "package notifier\nchannel \"#ops\"\n"),
        // A provider has no config file of its own here, so it is not read.
        ("plugins/@test/kanban.conf", BROKEN),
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
        r#"plugins/@local/notifier.conf:1:1: error: a settings file has no `package` line
package notifier
^^^^^^^
  hint: `top.conf` and plugin config files hold settings only
plugins/@test/kanban.conf:1:1: warning: @test/kanban is a provider plugin, which reads no config file, so this file is ignored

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
fn unreadable_files_are_errors() {
    let dir = tree(&[
        ("afkd.conf", "package main\nimport \"afkd\"\n"),
        ("afkd/selfdev.conf", "package afkd\n"),
    ]);
    fs::write(
        dir.path().join("afkd/latin1.conf"),
        b"package afkd\n// caf\xe9\n",
    )
    .unwrap();
    assert_rendered(
        &dir,
        &[],
        r#"afkd/latin1.conf:1:1: error: the file is not UTF-8 text

^
"#,
    );

    // A missing entry file loads an empty `main` and stops there.
    let empty = tempfile::tempdir().unwrap();
    let program = load_tree(&empty, &[]);
    assert!(program
        .render_diagnostics()
        .starts_with("afkd.conf:1:1: error: cannot read the file: No such file or directory"));
    assert_eq!(packages(&program), ["main"]);
    assert!(program.packages["main"].files.is_empty());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = dir.path().join("locked");
        write(&locked.join("x.conf"), BROKEN);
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
