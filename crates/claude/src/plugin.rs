//! Write the `claude` **plugin manifest** for a staged skills plugin
//! (ADR-0017 Revision §2/§4/§8).
//!
//! The engine stages an agent's resolved skills, flat, under a scratch plugin dir
//! (vendor-blind) and hands that dir to this provider. A `--plugin-dir` plugin only
//! loads skills when it carries a manifest at `<plugin>/.claude-plugin/plugin.json`
//! (a manifest-less dir loads zero skills — empirically required, Revision "Empirical
//! basis"). So before the spawn the provider writes that manifest **host-side**
//! (afkd writes it unconfined; it is afkd's own scratch, ADR-0019 §2). This is
//! the one place the vendor plugin literals — `.claude-plugin`, `plugin.json` — live
//! beside the `--plugin-dir` flag in [`crate::args`]; the engine names none of them.

use std::io;
use std::path::{Path, PathBuf};

/// The plugin-metadata subdirectory the `claude` CLI reads a plugin's manifest from
/// (vendor literal): `<plugin-dir>/.claude-plugin/plugin.json`.
const PLUGIN_META_DIR: &str = ".claude-plugin";

/// The plugin manifest filename the `claude` CLI requires for a `--plugin-dir`
/// plugin to load any skills (vendor literal).
const PLUGIN_MANIFEST: &str = "plugin.json";

/// The plugin name afkd gives the staged skills plugin. Skills are addressed
/// `<plugin>:<skill>` by the CLI; a headless `-p` worker auto-surfaces a skill by
/// its `description`, so the name is cosmetic but must be a stable identifier.
pub(crate) const PLUGIN_NAME: &str = "afkd-skills";

/// The path to a staged plugin's manifest file:
/// `<plugin_dir>/.claude-plugin/plugin.json`.
pub(crate) fn manifest_path(plugin_dir: &Path) -> PathBuf {
    plugin_dir.join(PLUGIN_META_DIR).join(PLUGIN_MANIFEST)
}

/// The manifest JSON body for the staged skills plugin. Minimal by design: a
/// `--plugin-dir` plugin needs only a `name` to load; the skills themselves are
/// discovered from the flat `skills/` dir the engine staged into.
pub(crate) fn manifest_contents() -> String {
    format!("{{\n  \"name\": \"{PLUGIN_NAME}\"\n}}\n")
}

/// Write the plugin manifest into `plugin_dir` so the CLI loads the staged skills
/// (ADR-0017 Revision §2). Creates the `.claude-plugin/` parent. Host-side and
/// unconfined: this writes only under the run's own scratch (ADR-0019 §2).
///
/// Best-effort by the same policy as skill staging (Revision "What does NOT
/// change"): the caller logs and proceeds on failure rather than faulting the run.
pub(crate) fn write_manifest(plugin_dir: &Path) -> io::Result<()> {
    let path = manifest_path(plugin_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, manifest_contents())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_path_is_under_the_claude_plugin_meta_dir() {
        let path = manifest_path(Path::new("/scratch/run1/claude-plugin"));
        assert_eq!(
            path,
            Path::new("/scratch/run1/claude-plugin/.claude-plugin/plugin.json")
        );
    }

    #[test]
    fn manifest_contents_is_valid_json_naming_the_plugin() {
        let body = manifest_contents();
        let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
        assert_eq!(
            value.get("name").and_then(|v| v.as_str()),
            Some(PLUGIN_NAME)
        );
    }

    #[test]
    fn write_manifest_creates_the_meta_dir_and_a_loadable_manifest() {
        let dir = tempfile::TempDir::new().unwrap();
        let plugin = dir.path().join("claude-plugin");
        write_manifest(&plugin).expect("manifest written");
        let path = manifest_path(&plugin);
        assert!(path.exists(), "manifest file present");
        let body = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON on disk");
        assert_eq!(
            value.get("name").and_then(|v| v.as_str()),
            Some(PLUGIN_NAME)
        );
    }
}
