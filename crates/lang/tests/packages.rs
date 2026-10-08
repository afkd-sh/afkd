//! The package loader over real directory trees (lang-v2 §3, §16.6, §17.1): a directory
//! is a package, imports are paths from the config root, the `package` line's error, the
//! §18.2 "Packages" errors, per-file imports, conf packs, `daemon` blocks and companion
//! config files, each as the full §18.1 text a user reads, so every caret on a `package`
//! or `import` line is pinned.

mod support;

use std::fs;
use std::path::Path;

use afkd_lang::{
    load, load_from, resolve, InstalledPlugin, LoadOptions, LoadedPackage, PackageOrigin,
    PluginShape, Program, Tree,
};
use support::{env_of, values, with_env};
use tempfile::TempDir;

/// A `.afkd` file that is an error wherever it is read.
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
    let opts = LoadOptions { installed };
    load(&dir.path().join("daemon.afkd"), &opts)
}

#[track_caller]
fn assert_rendered(dir: &TempDir, installed: &[InstalledPlugin], expected: &str) {
    assert_eq!(load_tree(dir, installed).render_diagnostics(), expected);
}

/// The resolver's diagnostics for a loaded program, with nothing installed.
fn resolved(program: &Program) -> String {
    let env = env_of(&[]);
    resolve(program, &with_env(&[], &env)).render_diagnostics(program)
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
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/selfdev/daemon.afkd");
    let kanban = InstalledPlugin {
        name: "@test/kanban".into(),
        dir: "/nonexistent/plugins/@test/kanban".into(),
        shape: PluginShape::Provider,
    };
    let installed = [kanban];
    let opts = LoadOptions {
        installed: &installed,
    };
    let program = load(&entry, &opts);
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(packages(&program), ["main", "selfdev", "shared"]);

    let selfdev = &program.packages["selfdev"];
    assert_eq!(selfdev.origin, PackageOrigin::Tree);
    assert_eq!(selfdev.path.as_deref(), Some("selfdev"));
    assert_eq!(files(&program, selfdev), ["selfdev/selfdev.afkd"]);
    assert_eq!(package_imports(selfdev, 0), [("shared", "shared", true)]);
    let names: Vec<&str> = selfdev.files[0]
        .imports
        .plugins
        .iter()
        .map(|i| i.name.as_str())
        .collect();
    assert_eq!(names, ["@test/kanban"]);
    assert_eq!(files(&program, &program.packages["main"]), ["daemon.afkd"]);
    assert_eq!(program.packages["main"].path, None);
    assert_eq!(
        files(&program, &program.packages["shared"]),
        ["shared/queues.afkd"]
    );

    // Without the plugin installed, its import is the one error.
    let program = load(&entry, &LoadOptions::default());
    assert_eq!(
        program.render_diagnostics(),
        r#"selfdev/selfdev.afkd:11:8: error: plugin "@test/kanban" is not installed
import "@test/kanban"
       ^^^^^^^^^^^^^^
  hint: `afkd plugins` lists what is installed; `afkd install <source>` adds a plugin
"#
    );
}

#[test]
fn a_tree_without_package_lines_loads() {
    let dir = tree(&[
        (
            "daemon.afkd",
            "#!/usr/bin/env afkd\n// the daemon: no package line anywhere\nimport \"shared\"; import \"core\"; import \"core:schedule\"\nimport \"clients/acme\"\n\nwelcome :: service(manual) {\n  on_run(run: core.Run) {\n    shared.greet(\"main\")\n  }\n}\n",
        ),
        ("extra.afkd", "REPO :: \"/srv/afkd\"\n"),
        (
            "shared/queues.afkd",
            "develop :: queue { capacity 1 }\n\ngreet :: proc(who: string) {\n  $ echo hello #{who}\n}\n",
        ),
        // A subdirectory is a package of its own, and nothing imports this one.
        ("shared/drafts/wip.afkd", BROKEN),
        (
            "clients/acme/請求.afkd",
            "import \"shared\"; import \"core\"; import \"core:schedule\"\n\ny :: service(manual) {\n  description \"Acme — 請求書の送付\"\n  on_run(run: core.Run) {\n    shared.greet(\"acme\")\n  }\n}\n",
        ),
    ]);
    let program = load_tree(&dir, &[]);
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(packages(&program), ["acme", "main", "shared"]);

    let main = &program.packages["main"];
    assert_eq!(files(&program, main), ["daemon.afkd", "extra.afkd"]);
    assert_eq!(
        package_imports(main, 0),
        [("shared", "shared", true), ("acme", "clients/acme", true)]
    );
    let acme = &program.packages["acme"];
    assert_eq!(acme.path.as_deref(), Some("clients/acme"));
    assert_eq!(acme.dir, dir.path().join("clients/acme"));
    assert_eq!(files(&program, acme), ["clients/acme/請求.afkd"]);
    let shared = &program.packages["shared"];
    assert_eq!(shared.path.as_deref(), Some("shared"));
    assert_eq!(files(&program, shared), ["shared/queues.afkd"]);
    // An import's path span is the string, quotes included.
    let import = &main.files[0].imports.packages[1];
    let text = program.source(main.files[0].id).text();
    assert_eq!(
        &text[import.path_span.start..import.path_span.end],
        "\"clients/acme\""
    );

    // Identities are `package.name`, the package being the directory's name (§3.6).
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    assert_eq!(resolved.render_diagnostics(&program), "");
    assert_eq!(
        values(&resolved, "shared"),
        r#"develop [shared.develop] = -
greet [shared.greet] = -
"#
    );
    assert_eq!(
        values(&resolved, "acme"),
        r#"y [acme.y] = -
"#
    );
    assert_eq!(
        values(&resolved, "main"),
        r#"REPO [REPO] = "/srv/afkd"
welcome [welcome] = -
"#
    );
}

#[test]
fn a_package_line_is_an_error() {
    let dir = tree(&[
        (
            "daemon.afkd",
            "#!/usr/bin/env afkd\n// 監視\npackage main // the entry\n\nimport \"shared\"\nimport \"@local/notes\"\n",
        ),
        // A stray copy of the old selfdev package, moved into the root: a line naming
        // another package is the same error.
        (
            "extra.afkd",
            "// moved up from selfdev/\npackage selfdev\n\nPROMPTS :: \"docs/agents\"\n",
        ),
        (
            "shared/queues.afkd",
            "package shared\n\n\ndevelop :: queue { capacity 2 } // 名前 🦀: the lane every card of the board waits in\n",
        ),
        // Mid-file, with nothing after it.
        ("shared/procs.afkd", "greet :: proc() { }\npackage shared\n"),
        (
            "plugins/@local/notes/agents.afkd",
            "/* notes */ package notes\ntriage :: agent(claude) { model \"opus\" }\n",
        ),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    let program = load_tree(&dir, &installed);
    assert_eq!(
        program.render_diagnostics(),
        r#"daemon.afkd:3:1: error: a file's package is its directory; delete this line
package main // the entry
^^^^^^^^^^^^
  hint: without it, the file goes on with `import "shared"` (daemon.afkd:5)
extra.afkd:2:1: error: a file's package is its directory; delete this line
package selfdev
^^^^^^^^^^^^^^^
  hint: without it, the file goes on with `PROMPTS :: "docs/agents"` (extra.afkd:4)
shared/procs.afkd:2:1: error: a file's package is its directory; delete this line
package shared
^^^^^^^^^^^^^^
  hint: nothing follows it in the file
shared/queues.afkd:1:1: error: a file's package is its directory; delete this line
package shared
^^^^^^^^^^^^^^
  hint: without it, the file goes on with `develop :: queue { capacity 2 } // 名前 🦀: the lane every card…` (shared/queues.afkd:4)
plugins/@local/notes/agents.afkd:1:13: error: a file's package is its directory; delete this line
/* notes */ package notes
            ^^^^^^^^^^^^^
  hint: without it, the file goes on with `triage :: agent(claude) { model "opus" }` (plugins/@local/notes/agents.afkd:2)
"#
    );
    assert!(program.has_errors());
    // Each file still joins the package its directory gives, so nothing cascades.
    assert_eq!(packages(&program), ["main", "notes", "shared"]);
    assert_eq!(
        files(&program, &program.packages["main"]),
        ["daemon.afkd", "extra.afkd"]
    );
    assert_eq!(
        files(&program, &program.packages["shared"]),
        ["shared/procs.afkd", "shared/queues.afkd"]
    );
    assert_eq!(
        files(&program, &program.packages["notes"]),
        ["plugins/@local/notes/agents.afkd"]
    );
}

#[test]
fn a_missing_import_directory() {
    let dir = tree(&[
        (
            "daemon.afkd",
            "import \"shard\"\nimport \"clients/acme\"\nimport \"notes\"\nimport \"extra.afkd\"\n",
        ),
        ("extra.afkd", ""),
        ("shared/queues.afkd", ""),
        ("selfdev/selfdev.afkd", ""),
        // Neither holds a package file directly, and neither is a package name, so
        // neither is listed.
        ("clients/globex/x.afkd", ""),
        ("Media/x.afkd", ""),
        ("notes/README.md", "# notes\n"),
        (".git/config.afkd", ""),
        ("plugins/@local/notes/agents.afkd", ""),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"daemon.afkd:1:8: error: no package directory "shard" under the config root
import "shard"
       ^^^^^^^
  hint: did you mean import "shared"?
  note: importable directories: selfdev, shared
daemon.afkd:2:8: error: no package directory "clients/acme" under the config root
import "clients/acme"
       ^^^^^^^^^^^^^^
  hint: create the directory, or import one the note lists
  note: importable directories: selfdev, shared
daemon.afkd:3:8: error: "notes/" holds no .afkd file, so it is not a package
import "notes"
       ^^^^^^^
  hint: add a .afkd file to it, or import a directory the note lists
  note: importable directories: selfdev, shared
daemon.afkd:4:8: error: no package directory "extra.afkd" under the config root
import "extra.afkd"
       ^^^^^^^^^^^^
  hint: create the directory, or import one the note lists
  note: importable directories: selfdev, shared
"#,
    );
    // The imports load nothing, so a use of their names reports nothing more.
    let program = load_tree(&dir, &[]);
    assert_eq!(packages(&program), ["main"]);
    let main = &program.packages["main"];
    assert!(package_imports(main, 0)
        .iter()
        .all(|(_, _, loaded)| !loaded));

    let dir = tree(&[("daemon.afkd", "// 監視\nimport \"shared\"\n")]);
    assert_rendered(
        &dir,
        &[],
        r#"daemon.afkd:2:8: error: no package directory "shared" under the config root
import "shared"
       ^^^^^^^^
  hint: create the directory, or import one the note lists
  note: the config root has no package directories
"#,
    );
}

#[test]
fn import_paths_are_from_the_root() {
    let dir = tree(&[
        (
            "daemon.afkd",
            "import \"clients/acme\"\nimport \"../shared\"\nimport \"shared/../clients/acme\"\nimport \"/shared\"\nimport \"shared/\"\nimport \"clients//acme\"\nimport \"./shared\"\nimport \".\"\n",
        ),
        // From `clients/acme/`, "util" is still the root's `util/`, never a neighbour.
        ("clients/acme/x.afkd", "import \"util\"\n"),
        ("clients/acme/util/u.afkd", BROKEN),
        ("util/u.afkd", "LIMIT :: 3\n"),
        ("shared/queues.afkd", ""),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"daemon.afkd:2:8: error: an import path cannot go up with ".."
import "../shared"
       ^^^^^^^^^^^
  hint: import paths start at the config root, whichever file imports them
daemon.afkd:3:8: error: an import path cannot go up with ".."
import "shared/../clients/acme"
       ^^^^^^^^^^^^^^^^^^^^^^^^
  hint: import paths start at the config root, whichever file imports them
daemon.afkd:4:8: error: an import path is relative to the config root
import "/shared"
       ^^^^^^^^^
  hint: write import "shared"
daemon.afkd:5:8: error: an import path has no trailing "/"
import "shared/"
       ^^^^^^^^^
  hint: write import "shared"
daemon.afkd:6:8: error: an import path has no empty or "." segments
import "clients//acme"
       ^^^^^^^^^^^^^^^
  hint: write import "clients/acme"
daemon.afkd:7:8: error: an import path has no empty or "." segments
import "./shared"
       ^^^^^^^^^^
  hint: write import "shared"
daemon.afkd:8:8: error: an import path has no empty or "." segments
import "."
       ^^^
  hint: name a directory under the config root, as in import "shared"
"#,
    );
    let program = load_tree(&dir, &[]);
    assert_eq!(packages(&program), ["acme", "main", "util"]);
    assert_eq!(files(&program, &program.packages["util"]), ["util/u.afkd"]);

    // `import ""` is the parser's to report, and the loader adds nothing.
    let dir = tree(&[("daemon.afkd", "import \"\"\n")]);
    assert_rendered(
        &dir,
        &[],
        r#"daemon.afkd:1:8: error: an import path is empty
import ""
       ^^
  hint: name a directory under the config root, as in import "shared"
"#,
    );
}

#[test]
fn plugins_is_not_a_package_path() {
    let dir = tree(&[
        (
            "daemon.afkd",
            "import \"plugins/@local/notes\"\nimport \"plugins\"\nimport \"plugins/notes\"\n",
        ),
        ("plugins/@local/notes/agents.afkd", BROKEN),
        ("plugins/notes/agents.afkd", BROKEN),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    assert_rendered(
        &dir,
        &installed,
        r#"daemon.afkd:1:8: error: plugins/ holds installed plugins, not packages
import "plugins/@local/notes"
       ^^^^^^^^^^^^^^^^^^^^^^
  hint: import a plugin by its name: import "@local/notes"
daemon.afkd:2:8: error: plugins/ holds installed plugins, not packages
import "plugins"
       ^^^^^^^^^
  hint: import a plugin by its name: import "@scope/name"
daemon.afkd:3:8: error: plugins/ holds installed plugins, not packages
import "plugins/notes"
       ^^^^^^^^^^^^^^^
  hint: import a plugin by its name: import "@scope/name"
"#,
    );
}

#[test]
fn a_directory_name_must_be_a_package_name() {
    let dir = tree(&[
        (
            "daemon.afkd",
            "import \"clients/Acme-Corp\"\nimport \"05-jobs\"\nimport \"sh\"\nimport \"queue\"\nimport \"媒体\"\nimport \"_private\"\n",
        ),
        ("clients/Acme-Corp/x.afkd", BROKEN),
        ("05-jobs/backup.afkd", BROKEN),
        ("sh/tools.afkd", BROKEN),
        ("queue/q.afkd", BROKEN),
        ("媒体/x.afkd", BROKEN),
        ("_private/x.afkd", BROKEN),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"daemon.afkd:1:8: error: directory "clients/Acme-Corp/" cannot be a package: "Acme-Corp" is not a lower_snake name
import "clients/Acme-Corp"
       ^^^^^^^^^^^^^^^^^^^
  hint: rename the directory to "acme_corp"
daemon.afkd:2:8: error: directory "05-jobs/" cannot be a package: "05-jobs" is not a lower_snake name
import "05-jobs"
       ^^^^^^^^^
  hint: rename the directory to a lower_snake name
daemon.afkd:3:8: error: directory "sh/" cannot be a package: "sh" is a reserved word
import "sh"
       ^^^^
  hint: rename the directory
daemon.afkd:4:8: error: directory "queue/" cannot be a package: "queue" is a reserved word
import "queue"
       ^^^^^^^
  hint: rename the directory
daemon.afkd:5:8: error: directory "媒体/" cannot be a package: "媒体" is not a lower_snake name
import "媒体"
       ^^^^^^
  hint: rename the directory to a lower_snake name
daemon.afkd:6:8: error: directory "_private/" cannot be a package: "_private" is not a lower_snake name
import "_private"
       ^^^^^^^^^^
  hint: rename the directory to "private"
"#,
    );
    assert_eq!(packages(&load_tree(&dir, &[])), ["main"]);
}

#[test]
fn two_packages_named_alike() {
    // Identities are `package.name`, so `a/util` and `b/util` cannot both load: the
    // first import keeps the name, and a later one is refused, reported once.
    let dir = tree(&[
        ("daemon.afkd", "import \"a/util\"\n"),
        (
            "extra.afkd",
            "import \"core\"\nimport \"core:schedule\"\nimport \"b/util\"\n\nbeat :: service(manual) {\n  on_run(run: core.Run) {\n    $ echo #{util.LIMIT}\n  }\n}\n",
        ),
        ("more.afkd", "import \"b/util\"\n"),
        ("a/util/x.afkd", "LIMIT :: 3\n"),
        ("b/util/y.afkd", BROKEN),
    ]);
    let program = load_tree(&dir, &[]);
    assert_eq!(
        program.render_diagnostics(),
        r#"extra.afkd:3:8: error: two packages named "util": a/util/ and b/util/
import "b/util"
       ^^^^^^^^
  note: a/util/ is loaded first (daemon.afkd:1)
  hint: identities are package.name, so no two loaded packages may share a name: rename one directory
"#
    );
    assert_eq!(packages(&program), ["main", "util"]);
    let util = &program.packages["util"];
    assert_eq!(util.path.as_deref(), Some("a/util"));
    let main = &program.packages["main"];
    assert_eq!(package_imports(main, 1), [("util", "b/util", false)]);
    assert_eq!(package_imports(main, 2), [("util", "b/util", false)]);
    // `util.LIMIT` in `extra.afkd` is not `a/util`'s, and reports nothing more.
    assert_eq!(resolved(&program), "");

    // A tree package and a conf pack, whichever loads first.
    let dir = tree(&[
        ("daemon.afkd", "import \"notes\"\nimport \"@local/notes\"\n"),
        ("notes/notes.afkd", ""),
        ("plugins/@local/notes/agents.afkd", BROKEN),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    assert_rendered(
        &dir,
        &installed,
        r#"daemon.afkd:2:8: error: two packages named "notes": notes/ and plugins/@local/notes/
import "@local/notes"
       ^^^^^^^^^^^^^^
  note: notes/ is loaded first (daemon.afkd:1)
  note: "@local/notes" is a conf pack, and its package is its leaf
  hint: identities are package.name, so no two loaded packages may share a name: rename the directory
"#,
    );
    let dir = tree(&[
        (
            "daemon.afkd",
            "import \"@local/notes\"\nimport \"jobs/notes\"\n",
        ),
        ("jobs/notes/notes.afkd", BROKEN),
        ("plugins/@local/notes/agents.afkd", ""),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    assert_rendered(
        &dir,
        &installed,
        r#"daemon.afkd:2:8: error: two packages named "notes": plugins/@local/notes/ and jobs/notes/
import "jobs/notes"
       ^^^^^^^^^^^^
  note: plugins/@local/notes/ is loaded first (daemon.afkd:1)
  note: "@local/notes" is a conf pack, and its package is its leaf
  hint: identities are package.name, so no two loaded packages may share a name: rename the directory
"#,
    );

    // Two packs with one leaf: the second import is refused, and only once.
    let dir = tree(&[
        (
            "daemon.afkd",
            "import \"@local/notes\"\nimport \"@acme/notes\"\n",
        ),
        ("more.afkd", "import \"@acme/notes\"\n"),
        ("plugins/@local/notes/agents.afkd", ""),
        ("plugins/@acme/notes/agents.afkd", BROKEN),
    ]);
    let installed = [
        plugin(&dir, "@local/notes", PluginShape::ConfPack),
        plugin(&dir, "@acme/notes", PluginShape::ConfPack),
    ];
    assert_rendered(
        &dir,
        &installed,
        r#"daemon.afkd:2:8: error: two packages named "notes": plugins/@local/notes/ and plugins/@acme/notes/
import "@acme/notes"
       ^^^^^^^^^^^^^
  note: plugins/@local/notes/ is loaded first (daemon.afkd:1)
  note: "@local/notes" is a conf pack, and its package is its leaf
  note: "@acme/notes" is a conf pack, and its package is its leaf
  hint: two conf packs sharing a leaf cannot both be imported
"#,
    );

    // No pack may take main's name.
    let dir = tree(&[
        ("daemon.afkd", "import \"@acme/main\"\n"),
        ("plugins/@acme/main/agents.afkd", BROKEN),
    ]);
    let installed = [plugin(&dir, "@acme/main", PluginShape::ConfPack)];
    assert_rendered(
        &dir,
        &installed,
        r#"daemon.afkd:1:8: error: two packages named "main": ./ and plugins/@acme/main/
import "@acme/main"
       ^^^^^^^^^^^^
  note: ./ is package main, the entry file's directory
  note: "@acme/main" is a conf pack, and its package is its leaf
  hint: a conf pack whose leaf is main cannot be imported
"#,
    );
}

#[test]
fn an_unimported_directory_is_never_read() {
    let dir = tree(&[
        ("daemon.afkd", "import \"shared\"\n"),
        ("shared/queues.afkd", "develop :: queue\n"),
        // None of these is imported, or a file of a package that is.
        ("old/daemon.afkd", BROKEN),
        ("old/selfdev.afkd", "import \"older\"\n"),
        ("shared/drafts/wip.afkd", BROKEN),
        ("runs/afkd.develop/260928-145612/copy.afkd", BROKEN),
        ("plugins/@local/notes/agents.afkd", BROKEN),
        ("旧 copy é/x.afkd", BROKEN),
        // Nor is a hidden or non-`.afkd` file in the root, or the client's `top.afkd`.
        (".scratch.afkd", BROKEN),
        (".git/config.afkd", BROKEN),
        ("notes.txt", BROKEN),
        ("stale.conf", BROKEN),
        ("top.afkd", "endpoint \"orion:8788\"\ncolor    truecolor\n"),
        // A `top.afkd` in a package directory is one more file of it.
        ("shared/top.afkd", "discuss :: queue\n"),
    ]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = dir.path().join("locked");
        write(&locked.join("x.afkd"), BROKEN);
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
    assert_eq!(files(&program, &program.packages["main"]), ["daemon.afkd"]);
    assert_eq!(
        files(&program, &program.packages["shared"]),
        ["shared/queues.afkd", "shared/top.afkd"]
    );
    // Only the files of loaded packages were read.
    let read: Vec<&str> = program.sources.iter().map(|s| s.path()).collect();
    assert_eq!(
        read,
        ["daemon.afkd", "shared/queues.afkd", "shared/top.afkd"]
    );
}

#[cfg(unix)]
#[test]
fn symlinks_are_followed() {
    use std::os::unix::fs::symlink;
    let dir = tree(&[("daemon.afkd", "import \"lib\"\n")]);
    let outside = tempfile::tempdir().unwrap();
    write(&outside.path().join("extra.afkd"), "X :: 1\n");
    write(&outside.path().join("lib/lib.afkd"), "Y :: 2\n");
    write(&outside.path().join("lib/linked.afkd"), "Z :: 3\n");
    symlink(
        outside.path().join("extra.afkd"),
        dir.path().join("extra.afkd"),
    )
    .unwrap();
    symlink(outside.path().join("lib"), dir.path().join("lib")).unwrap();
    let program = load_tree(&dir, &[]);
    assert_eq!(program.render_diagnostics(), "");
    assert_eq!(
        files(&program, &program.packages["main"]),
        ["daemon.afkd", "extra.afkd"]
    );
    assert_eq!(
        files(&program, &program.packages["lib"]),
        ["lib/lib.afkd", "lib/linked.afkd"]
    );
}

#[test]
fn import_cycles_name_the_chain() {
    let dir = tree(&[
        ("daemon.afkd", "import \"apps\"\n"),
        ("apps/selfdev.afkd", "import \"shared\"\n"),
        ("shared/queues.afkd", "import \"clients/hooks\"\n"),
        ("clients/hooks/hooks.afkd", "import \"apps\"\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"clients/hooks/hooks.afkd:1:8: error: import cycle: apps -> shared -> hooks -> apps
import "apps"
       ^^^^^^
  hint: move what the packages share into one that each of them imports
"#,
    );
    // Every package on the cycle still loads, so its own errors are reported.
    assert_eq!(
        packages(&load_tree(&dir, &[])),
        ["apps", "hooks", "main", "shared"]
    );

    let dir = tree(&[
        ("daemon.afkd", "import \"apps\"\n"),
        ("apps/selfdev.afkd", "import \"apps\"\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"apps/selfdev.afkd:1:8: error: import cycle: apps -> apps
import "apps"
       ^^^^^^
  hint: a package sees its own names without importing itself
"#,
    );
}

#[test]
fn main_cannot_be_imported() {
    let dir = tree(&[
        ("daemon.afkd", "import \"apps\"\n"),
        (
            "apps/selfdev.afkd",
            "import \"main\"\nimport \"apps/main\"\n",
        ),
        ("main/x.afkd", BROKEN),
        ("apps/main/x.afkd", BROKEN),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"apps/selfdev.afkd:1:8: error: `main` cannot be imported
import "main"
       ^^^^^^
  hint: package main is the entry file's directory; move what others need into a package of its own
apps/selfdev.afkd:2:8: error: `main` cannot be imported
import "apps/main"
       ^^^^^^^^^^^
  hint: package main is the entry file's directory; move what others need into a package of its own
"#,
    );
}

#[test]
fn imports_are_per_file() {
    let dir = tree(&[
        ("daemon.afkd", "import \"apps\"\n"),
        (
            "apps/agents.afkd",
            "// the agents\n\nimport \"shared\"\nimport \"@test/kanban\" as board\n",
        ),
        ("apps/services.afkd", "import \"@acme/kanban\"\n"),
        ("shared/queues.afkd", ""),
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
    assert!(package_imports(apps, 1).is_empty());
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
fn a_companion_cannot_be_imported() {
    let dir = tree(&[("daemon.afkd", "// 監視\nimport \"@examples/web_ui\"\n")]);
    let installed = [plugin(&dir, "@examples/web_ui", PluginShape::Companion)];
    assert_rendered(
        &dir,
        &installed,
        r#"daemon.afkd:2:8: error: companion plugin "@examples/web_ui" cannot be imported
import "@examples/web_ui"
       ^^^^^^^^^^^^^^^^^^
  hint: a companion runs whenever it is installed; its settings live in plugins/@examples/web_ui.afkd
"#,
    );
}

#[test]
fn a_plugin_that_is_not_installed_suggests_the_nearest_that_is() {
    // A near miss of an importable plugin, a companion that would be nearer but cannot
    // be imported, and one with nothing near.
    let dir = tree(&[(
        "daemon.afkd",
        "// 監視\nimport \"@test/kanbn\"\nimport \"@examples/web_uj\"\nimport \"@zz/日本\"\n",
    )]);
    let installed = [
        plugin(&dir, "@test/kanban", PluginShape::Provider),
        plugin(&dir, "@examples/web_ui", PluginShape::Companion),
    ];
    assert_rendered(
        &dir,
        &installed,
        r##"daemon.afkd:2:8: error: plugin "@test/kanbn" is not installed
import "@test/kanbn"
       ^^^^^^^^^^^^^
  hint: did you mean import "@test/kanban"?
  hint: `afkd plugins` lists what is installed; `afkd install <source>` adds a plugin
daemon.afkd:3:8: error: plugin "@examples/web_uj" is not installed
import "@examples/web_uj"
       ^^^^^^^^^^^^^^^^^^
  hint: `afkd plugins` lists what is installed; `afkd install <source>` adds a plugin
daemon.afkd:4:8: error: plugin "@zz/日本" is not installed
import "@zz/日本"
       ^^^^^^^^^^
  hint: `afkd plugins` lists what is installed; `afkd install <source>` adds a plugin
"##,
    );
}

#[test]
fn a_conf_pack_loads_through_its_import() {
    let dir = tree(&[
        ("daemon.afkd", "// 監視\n\nimport \"@local/notes\"\n"),
        (
            "plugins/@local/notes/agents.afkd",
            "// the pack's agents\n\ntriage :: agent(claude) { model \"opus\" }\n",
        ),
        ("plugins/@local/notes/services.afkd", ""),
        (
            "plugins/@local/notes/afkd-plugin.toml",
            "shape = \"conf-pack\"\n",
        ),
        ("plugins/@local/notes/.draft.afkd", BROKEN),
        ("plugins/@local/notes/old/services.afkd", BROKEN),
        ("plugins/@local/notes/drafts.afkd/services.afkd", BROKEN),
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
            "plugins/@local/notes/agents.afkd",
            "plugins/@local/notes/services.afkd"
        ]
    );

    // Not imported, the pack is never read, broken files and all.
    let dir = tree(&[
        ("daemon.afkd", ""),
        ("plugins/@local/notes/agents.afkd", BROKEN),
        ("plugins/@local/notes/services.afkd", BROKEN),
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
            "daemon.afkd",
            "import \"@local/notes\" as other\n\nX     :: other.LIMIT\nLABEL :: \"#{other.TITLE} — 監視\"\n",
        ),
        (
            "plugins/@local/notes/limits.afkd",
            "LIMIT :: 3\nTITLE :: \"ノート\"\n",
        ),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    let program = load_tree(&dir, &installed);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&installed, &env));
    assert_eq!(
        program.render_diagnostics() + &resolved.render_diagnostics(&program),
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
fn a_conf_pack_import_can_close_a_cycle() {
    let dir = tree(&[
        ("daemon.afkd", "import \"apps\"\n"),
        ("apps/selfdev.afkd", "import \"@local/notes\"\n"),
        ("plugins/@local/notes/agents.afkd", "import \"apps\"\n"),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    assert_rendered(
        &dir,
        &installed,
        r#"plugins/@local/notes/agents.afkd:1:8: error: import cycle: apps -> @local/notes -> apps
import "apps"
       ^^^^^^
  hint: move what the packages share into one that each of them imports
"#,
    );

    // Imported first from main, the pack is the node the cycle closes on.
    let dir = tree(&[
        ("daemon.afkd", "import \"@local/notes\"\n"),
        ("apps/selfdev.afkd", "import \"@local/notes\"\n"),
        ("plugins/@local/notes/agents.afkd", "import \"apps\"\n"),
    ]);
    let installed = [plugin(&dir, "@local/notes", PluginShape::ConfPack)];
    assert_rendered(
        &dir,
        &installed,
        r#"apps/selfdev.afkd:1:8: error: import cycle: @local/notes -> apps -> @local/notes
import "@local/notes"
       ^^^^^^^^^^^^^^
  hint: move what the packages share into one that each of them imports
"#,
    );
}

#[test]
fn daemon_blocks() {
    let dir = tree(&[
        (
            "daemon.afkd",
            "import \"apps\"\n\ndaemon {\n  listen   \"0.0.0.0:8788\"\n  password env.get(\"AFKD_PASSWORD\") ?? \"REPLACE_ME\"\n}\n",
        ),
        ("bind.afkd", "// 監視\n\ndaemon { runs_dir \"/srv/afkd/runs\" }\n"),
        ("apps/selfdev.afkd", "\ndaemon { }\n"),
        ("old/selfdev.afkd", "daemon { }\n"),
    ]);
    assert_rendered(
        &dir,
        &[],
        r#"bind.afkd:3:1: error: only one `daemon` block
daemon { runs_dir "/srv/afkd/runs" }
^^^^^^
  note: the first is here (daemon.afkd:3)
  hint: merge their settings into one block
apps/selfdev.afkd:2:1: error: a `daemon` block belongs in package main
daemon { }
^^^^^^
  hint: move it into a file of the entry file's directory
"#,
    );
}

#[test]
fn companion_config_files_load() {
    let dir = tree(&[
        ("daemon.afkd", ""),
        // §16.4's example.
        (
            "plugins/@examples/web_ui.afkd",
            "// ~/.config/afkd/plugins/@examples/web_ui.afkd\nport  8080\ntheme dark\ntoken env.get(\"WEB_UI_TOKEN\") ?? \"REPLACE_ME\"\n",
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
        r##"plugins/@local/notifier.afkd:1:1: error: a file's package is its directory; delete this line
package notifier
^^^^^^^^^^^^^^^^
  hint: without it, the file goes on with `channel "#ops"` (plugins/@local/notifier.afkd:2)
plugins/@test/kanban.afkd:1:1: warning: @test/kanban is a provider plugin, which reads no config file, so this file is ignored

^
  hint: its settings go in the services and agents of its kinds
"##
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
        ("daemon.afkd", ""),
        (
            "top.conf",
            "// 監視 dashboard, left from before v2 took .afkd\nendpoint \"orion:8788\"\ncolor    truecolor\n",
        ),
        // Only the root's is the client file; this one is in a directory nothing imports.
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
        ("daemon.afkd", "import \"apps\"\n"),
        ("apps/selfdev.afkd", ""),
    ]);
    fs::write(dir.path().join("apps/latin1.afkd"), b"// caf\xe9\n").unwrap();
    assert_rendered(
        &dir,
        &[],
        r#"apps/latin1.afkd:1:1: error: the file is not UTF-8 text

^
  hint: save it as UTF-8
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
        let dir = tree(&[("daemon.afkd", "import \"locked\"\n")]);
        let locked = dir.path().join("locked");
        write(&locked.join("x.afkd"), BROKEN);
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
    // One tree exercises each, with unicode in its text.
    let written: &[(&str, &str)] = &[
        (
            "daemon.afkd",
            "// 監視 the tree\nimport \"tools\"\nimport \"shared/agents\"\nimport \"missing\"\n\
             import \"notes\"\nimport \"@acme/pack\"\nimport \"Bad-Name\"\n",
        ),
        ("helpers.afkd", "LIMIT :: 3\n"),
        (".draft.afkd", BROKEN),
        ("top.afkd", BROKEN),
        ("top.conf", "color truecolor\n"),
        (
            "tools/tools.afkd",
            "import \"shared/agents\"\nRETRIES :: 2 // ✓\n",
        ),
        ("tools/z_more.afkd", "x :: (\n"),
        ("shared/agents/agents.afkd", "MODEL :: \"opus — 最上\"\n"),
        ("notes/readme.md", "not a package\n"),
        ("Bad-Name/x.afkd", ""),
        ("plugins/@acme/pack/pack.afkd", "PACK :: 1\n"),
        (
            "plugins/@examples/web_ui.afkd",
            "port 8080\ntheme \"ダーク\"\n",
        ),
        ("plugins/@examples/web_ui.conf", "port 9090\n"),
        ("plugins/@test/kanban.afkd", BROKEN),
        ("plugins/@nobody/gone.afkd", BROKEN),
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
        Path::new("daemon.afkd"),
        &LoadOptions {
            installed: &memory_installed,
        },
    );

    let rendered = disk.render_diagnostics();
    assert_eq!(memory.render_diagnostics(), rendered);
    for needle in [
        "no package directory \"missing\"",
        "\"notes/\" holds no .afkd file",
        "importable directories: tools",
        "Bad-Name",
        "tools/z_more.afkd:2:1: error",
        "top.conf:1:1: warning",
        "plugins/@examples/web_ui.conf:1:1: warning",
        "plugins/@test/kanban.afkd:1:1: warning",
        "plugins/@nobody/gone.afkd:1:1: warning",
    ] {
        assert!(
            rendered.contains(needle),
            "{needle:?} is not in:\n{rendered}"
        );
    }
    assert!(!rendered.contains(".draft"), "{rendered}");
    assert_eq!(packages(&memory), packages(&disk));
    assert_eq!(packages(&disk), ["agents", "main", "pack", "tools"]);
    for (name, package) in &disk.packages {
        assert_eq!(
            files(&memory, &memory.packages[name]),
            files(&disk, package),
            "{name}"
        );
    }
    assert_eq!(
        files(&disk, &disk.packages["main"]),
        ["daemon.afkd", "helpers.afkd"]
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
        [(
            "@examples/web_ui".to_string(),
            vec!["port".to_string(), "theme".to_string()]
        )]
    );
}

#[test]
fn a_memory_tree_holds_nothing_outside_its_root() {
    // A path that climbs out or is absolute names no file of a memory tree, so an import
    // cannot reach past the files it was handed.
    let held = std::collections::BTreeMap::from([
        (
            "daemon.afkd".to_string(),
            "import \"../outside\"\n".to_string(),
        ),
        ("lib/lib.afkd".to_string(), String::new()),
    ]);
    let program = load_from(
        Tree::Memory(&held),
        Path::new("daemon.afkd"),
        &LoadOptions::default(),
    );
    assert!(program.has_errors(), "{}", program.render_diagnostics());
    assert_eq!(packages(&program), ["main"]);

    let program = load_from(
        Tree::Memory(&held),
        Path::new("/daemon.afkd"),
        &LoadOptions::default(),
    );
    assert!(program
        .render_diagnostics()
        .contains("cannot read the file: entity not found"));
}
