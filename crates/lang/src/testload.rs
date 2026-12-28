//! The crate's own tests load a config the way the app does: a tree written to disk
//! and read through [`load_config_from`], with no plugin installed, every skill resolving and
//! claude's and codex's agent kinds declared.

use std::fs;

use crate::loader::{load_config_from, ConfigOptions};
use crate::model::Config;
use crate::{AgentDecl, PluginSchema, Schemas, Tree};

/// No plugin is installed; every skill resolves; the agent kinds are the fixture's.
struct NoPlugins;

impl Schemas for NoPlugins {
    fn plugin(&self, _: &str) -> Option<&PluginSchema> {
        None
    }

    fn has_skill(&self, _: &str) -> bool {
        true
    }

    fn agents(&self) -> &'static [AgentDecl] {
        crate::agent::fixture()
    }
}

/// `files` written under a fresh directory and loaded from its `daemon.afk`, which
/// must load clean: a fault panics with every finding's text.
pub(crate) fn config(files: &[(&str, &str)]) -> Config {
    let dir = tempfile::tempdir().expect("a temp dir");
    for (rel, text) in files {
        let path = dir.path().join(rel);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make a package dir");
        fs::write(path, text).expect("write a config file");
    }
    let env = |_: &str| None;
    let outcome = load_config_from(
        Tree::Disk,
        &dir.path().join("daemon.afk"),
        &ConfigOptions {
            installed: &[],
            schemas: &NoPlugins,
            env: &env,
            hostname: &|| "build-01".to_owned(),
            zone: None,
            by_hand: false,
            tests: crate::Tests::Skip,
        },
    );
    let faults: Vec<String> = outcome
        .errors
        .iter()
        .map(|finding| finding.error.to_string())
        .collect();
    outcome
        .config
        .unwrap_or_else(|| panic!("the config loads: {faults:#?}"))
}
