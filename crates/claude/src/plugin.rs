//! Writes the `claude` plugin manifest for a staged skills plugin: a `--plugin-dir`
//! plugin without `.claude-plugin/plugin.json` loads no skills. Written host-side before
//! the spawn, into afkd's own scratch; the engine names none of these literals.

use std::io;
use std::path::{Path, PathBuf};

/// The subdirectory the `claude` CLI reads a plugin's manifest from.
const PLUGIN_META_DIR: &str = ".claude-plugin";

/// The manifest filename a `--plugin-dir` plugin needs to load any skills.
const PLUGIN_MANIFEST: &str = "plugin.json";

/// The name afkd gives the staged skills plugin. A headless worker surfaces a skill by its
/// `description`, so the name is cosmetic but must stay stable.
pub(crate) const PLUGIN_NAME: &str = "afkd-skills";

/// The path to a staged plugin's manifest file.
pub(crate) fn manifest_path(plugin_dir: &Path) -> PathBuf {
    plugin_dir.join(PLUGIN_META_DIR).join(PLUGIN_MANIFEST)
}

/// Writes the plugin manifest into `plugin_dir`, creating `.claude-plugin/`. Minimal: the
/// plugin needs only a `name`, and the skills are found in the staged `skills/` dir. The
/// caller logs a failure and proceeds.
pub(crate) fn write_manifest(plugin_dir: &Path) -> io::Result<()> {
    let path = manifest_path(plugin_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, format!("{{\n  \"name\": \"{PLUGIN_NAME}\"\n}}\n"))
}
