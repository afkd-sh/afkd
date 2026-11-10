//! First-run config bootstrap: seed the default config into afkd's config directory. The config
//! is written only when absent; the user `skills` tier is never created, only skipped while
//! absent, so a skill there is safe.

use std::path::{Path, PathBuf};

use afkd_wire::paths::{anchor_unset, config_dir, Family, ENTRY_FILENAME, RETIRED_ENTRY_FILENAME};

/// The commented config template, compiled in and written verbatim to `daemon.afkd` when
/// neither it nor a retired v1 `afkd.conf` is there.
pub(crate) const CONFIG_TEMPLATE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/default-config.afkd"
));

/// A first-run bootstrap failure. Bootstrap runs before any config load, so a failed seed
/// aborts the run rather than loading a directory it just failed to seed. `pub`, so the CLI
/// renders it on the same config banner as the other pre-config faults.
#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    /// No home anchor is set, so the config directory cannot be located.
    #[error("{} to seed it", anchor_unset(Family::Config))]
    HomeUnset,
    /// A filesystem effect failed while seeding the config directory.
    #[error("could not seed afkd's config directory at {}: {source}", path.display())]
    Io {
        /// The path whose creation or write failed.
        path: PathBuf,
        /// The underlying I/O fault.
        source: std::io::Error,
    },
}

/// Seeds `~/.config/afkd/` on every run, even with an explicit `[PATH]`: the directory, and
/// the config template if absent. Idempotent. `validate` and `doctor` never call it.
///
/// # Errors
///
/// Returns [`BootstrapError::HomeUnset`] when no config directory can be named, and
/// [`BootstrapError::Io`] when the directory or the template cannot be written.
pub fn bootstrap_home() -> Result<(), BootstrapError> {
    let config_dir = config_dir().ok_or(BootstrapError::HomeUnset)?;
    bootstrap_into(&config_dir)
}

/// The testable core of [`bootstrap_home`], against an explicit config directory: create
/// that directory only, never the state or data ones, and seed the template iff neither it
/// nor a v1 config exists, so a home still holding a v1 config fails its load naming
/// `daemon.afkd` rather than running a starter in its place.
pub(crate) fn bootstrap_into(config_dir: &Path) -> Result<(), BootstrapError> {
    create_dir_all(config_dir)?;

    // Never clobber the user's file.
    let config_path = config_dir.join(ENTRY_FILENAME);
    if !config_path.exists() && !config_dir.join(RETIRED_ENTRY_FILENAME).exists() {
        write_file(&config_path, CONFIG_TEMPLATE.as_bytes())?;
    }
    Ok(())
}

/// `create_dir_all`, a fault mapped to a path-bearing [`BootstrapError::Io`].
fn create_dir_all(path: &Path) -> Result<(), BootstrapError> {
    std::fs::create_dir_all(path).map_err(|source| BootstrapError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Writes `bytes` to `path`, a fault mapped to a path-bearing [`BootstrapError::Io`].
fn write_file(path: &Path, bytes: &[u8]) -> Result<(), BootstrapError> {
    std::fs::write(path, bytes).map_err(|source| BootstrapError::Io {
        path: path.to_path_buf(),
        source,
    })
}
