//! Loading a config from text in a unit test.
//!
//! The loader reads only from disk (reference §12.1: a package is a directory), so a
//! test's text goes through a temp dir: [`write_tree`] writes the files, and
//! [`load_src`] / [`load_tree`] load them through the daemon's own seam
//! ([`configload::collecting`]) and hand back the lowered [`Config`].

use std::path::{Path, PathBuf};

use afkd_lang::Config;
use afkd_plugin_host::configload;

use crate::factories::ProviderRegistry;

pub(crate) use afkd_plugin_host::testutil::write_tree;

/// The std imports a one-service fixture of `service(<kind>)` writes on its first line:
/// `afkd`, for its slot's `afkd.Run`, and the package the kind comes from (reference §12.5).
/// A plugin's kind needs its plugin's import, which the fixture writes itself.
pub(crate) fn kind_imports(kind: &str) -> String {
    match kind {
        "interval" | "daily" | "hourly" | "monthly" | "manual" | "fswatch" | "webhook" => {
            format!("import \"afkd\"; import \"svc:{kind}\"")
        }
        _ => "import \"afkd\"".to_owned(),
    }
}

/// The config of the one-file program `src`, written as `daemon.afk`.
pub(crate) fn load_src(src: &str) -> Config {
    load_tree(&[("daemon.afk", src)])
}

/// The config of the package tree `files`, whose entry is `daemon.afk`, under the
/// built-in providers. Panics with every error's headline when it does not load, so a
/// broken fixture shows all of its faults, not only the first; warnings are ignored.
pub(crate) fn load_tree<S: AsRef<str>>(files: &[(&str, S)]) -> Config {
    load_tree_with(files, &ProviderRegistry::builtin())
}

/// [`load_tree`] under `providers`: a load reads the installed plugins' settings files
/// too, so a test comparing its config with one the daemon loaded loads it the same way.
pub(crate) fn load_tree_with<S: AsRef<str>>(
    files: &[(&str, S)],
    providers: &ProviderRegistry,
) -> Config {
    let (_dir, entry) = write_tree(files);
    load_entry(&entry, providers)
}

/// The configs of the one-file programs `old` and `new`, each written as `daemon.afk`
/// in turn in the **same** temp dir and loaded, as a reload reads an edited file: the
/// pair differs in the text alone, never in a path a load records.
pub(crate) fn reload_src(old: &str, new: &str) -> (Config, Config) {
    let providers = ProviderRegistry::builtin();
    let (_dir, entry) = write_tree(&[("daemon.afk", old)]);
    let before = load_entry(&entry, &providers);
    std::fs::write(&entry, new).expect("rewrite daemon.afk");
    (before, load_entry(&entry, &providers))
}

/// The config `entry` loads to under `providers`, panicking with every error's headline
/// when it does not load.
pub(crate) fn load_entry(entry: &Path, providers: &ProviderRegistry) -> Config {
    let outcome = configload::collecting(entry, &providers.plugins, crate::agents());
    if !outcome.errors.is_empty() {
        let errors: Vec<String> = outcome
            .errors
            .iter()
            .map(|finding| finding.error.to_string())
            .collect();
        panic!("the fixture does not load:\n{}", errors.join("\n"));
    }
    outcome
        .config
        .expect("a load with no error carries a config")
}

/// A plugins root holding one manifest this afkd refuses: `linear`'s trigger kind types its
/// setting `string`, the spelling `str` replaced. The dir, and the path of the manifest.
pub(crate) fn broken_plugins_root() -> (tempfile::TempDir, PathBuf) {
    let manifest = r#"name = "linear"
version = "0.3.1"
proto = 2
shape = "provider"
source = "https://example.com/afkd-linear"
exec = "afkd-linear"

[[kind]]
name = "linear"
role = "trigger"
main = true

  [[kind.setting]]
  name = "team"
  type = "string"
  required = true
"#;
    let rel = format!(
        "@local/linear/{}",
        afkd_plugin_host::plugins::MANIFEST_FILENAME
    );
    let (dir, _entry) = write_tree(&[(rel.as_str(), manifest)]);
    let path = dir.path().join(rel);
    (dir, path)
}
