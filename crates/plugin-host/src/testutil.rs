//! The fixtures the plugin host's and the daemon's tests share: realistic proto 2 manifests
//! ([`manifest_v2`]), a config tree written to disk ([`write_tree`], [`installed_tree`]),
//! since the loader reads only from disk (reference §12.1: a package is a directory), and the
//! agent kinds a load knows ([`agents`]).

#![allow(
    clippy::expect_used,
    clippy::missing_panics_doc,
    reason = "a fixture that cannot be built panics, as the test it serves would"
)]

use std::path::PathBuf;
use std::sync::LazyLock;

use afkd_lang::AgentDecl;

use crate::plugins::Plugins;

pub mod manifest_v2;

/// claude's and codex's declarations, read from their crates' manifests: the agent kinds the
/// tests' loads know. The plugin host links neither crate, so it reads their files.
#[must_use]
pub fn agents() -> &'static [AgentDecl] {
    static AGENTS: LazyLock<Vec<AgentDecl>> = LazyLock::new(|| {
        [
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../claude/afkd-plugin.toml"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../codex/afkd-plugin.toml"
            )),
        ]
        .into_iter()
        .map(|text| afkd_lang::manifest::read_agent(text).expect("a crate's agent manifest reads"))
        .collect()
    });
    &AGENTS
}

/// `files`, each a `(path relative to the dir, text)`, written verbatim under a fresh
/// temp dir; the dir and the path of its `daemon.afk`. Keep the dir for as long as a
/// test reads the files again (validate, doctor, reload, a daemon start).
#[must_use]
pub fn write_tree<S: AsRef<str>>(files: &[(&str, S)]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("a temp dir");
    for (rel, text) in files {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("mk a dir");
        std::fs::write(path, text.as_ref()).expect("write a file");
    }
    let entry = dir.path().join("daemon.afk");
    (dir, entry)
}

/// A `daemon.afk` with one manual service and no `daemon` block, for a test that writes
/// it as is or appends the block it reads.
pub const DAEMON_AFK: &str = "#!/usr/bin/env afk\n// the daemon\nimport \"afkd\"\nimport \"svc:manual\"\n\nhello :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n";

/// A config tree with the `@acme/kanban` provider and the `@examples/web_ui` companion
/// installed under its `plugins/`, and the plugins discovery loads over them — the path
/// daemon start, reload and `validate` all take — each with its state directory under the
/// tree's `state/`, so a child of one can start.
#[must_use]
pub fn installed_tree(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf, Plugins) {
    let web_ui = "name = \"@examples/web_ui\"\nversion = \"0.2.0\"\nproto = 2\n\
                  shape = \"companion\"\nsource = \"/src/web_ui\"\nexec = \"web_ui\"\n\
                  [[config.setting]]\nname = \"port\"\ntype = \"int\"\ndefault = 8770\n\
                  [[config.setting]]\nname = \"token\"\ntype = \"str\"\nrequired = true\n";
    let kanban = manifest_v2::kanban_fixture("@acme/kanban");
    let mut all: Vec<(&str, &str)> = vec![
        ("plugins/@acme/kanban/afkd-plugin.toml", &kanban),
        ("plugins/@examples/web_ui/afkd-plugin.toml", web_ui),
    ];
    all.extend_from_slice(files);
    let (dir, entry) = write_tree(&all);
    let (plugins, faults) = Plugins::load_from(&dir.path().join("plugins"));
    assert!(faults.is_empty(), "{faults:?}");
    let plugins = plugins.with_state_root(&dir.path().join("state"));
    (dir, entry, plugins)
}
