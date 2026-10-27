//! `afkd unpack-skills`: unpack every bundled skill into `~/.config/afkd/skills`, where they
//! shadow the bundled copies, with git-clone semantics: the target must be absent or empty, so
//! an existing user tier is never clobbered. Exec bits are preserved.

use std::path::PathBuf;

use crate::bootstrap::{bundled_skills, extract_bundled_skill, BootstrapError};
use crate::paths::{anchor_unset, config_dir, Family, SKILLS_SUBDIR_LEAF};

/// Where the bundled skills were written and how many, for the CLI's confirmation line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpackReport {
    /// The tier the skills were unpacked into.
    pub dest: PathBuf,
    /// How many bundled skills were unpacked.
    pub count: usize,
}

/// A failure of [`unpack_skills`], shaped like [`BootstrapError`] so the CLI renders both
/// through the same config-fault path.
#[derive(Debug, thiserror::Error)]
pub enum UnpackSkillsError {
    /// No home anchor is set, so the target cannot be located.
    #[error(
        "{} to unpack the bundled skills into its {SKILLS_SUBDIR_LEAF}/",
        anchor_unset(Family::Config)
    )]
    HomeUnset,
    /// The target already exists and is not empty.
    #[error(
        "refusing to unpack: {} already exists and is not empty; unpack-skills only \
         writes into an absent or empty skills directory (move or clear it first)",
        path.display()
    )]
    TargetNotEmpty {
        /// The non-empty target directory.
        path: PathBuf,
    },
    /// A filesystem effect failed while unpacking.
    #[error("could not unpack the bundled skills into {}: {source}", path.display())]
    Io {
        /// The path whose creation or write failed.
        path: PathBuf,
        /// The underlying I/O fault.
        source: std::io::Error,
    },
}

/// Unpacks every bundled skill into `~/.config/afkd/skills`, which must be absent or empty.
///
/// # Errors
///
/// Returns [`UnpackSkillsError::HomeUnset`] when the config directory cannot be named,
/// [`UnpackSkillsError::TargetNotEmpty`] when the skills folder already holds an entry, and
/// [`UnpackSkillsError::Io`] when a filesystem effect fails.
pub fn unpack_skills() -> Result<UnpackReport, UnpackSkillsError> {
    let config_dir = config_dir().ok_or(UnpackSkillsError::HomeUnset)?;
    let skills_root = config_dir.join(SKILLS_SUBDIR_LEAF);

    // Refuse a target holding any entry.
    if skills_root.exists() {
        let mut entries =
            std::fs::read_dir(&skills_root).map_err(|source| UnpackSkillsError::Io {
                path: skills_root.clone(),
                source,
            })?;
        if entries.next().is_some() {
            return Err(UnpackSkillsError::TargetNotEmpty { path: skills_root });
        }
    }
    std::fs::create_dir_all(&skills_root).map_err(|source| UnpackSkillsError::Io {
        path: skills_root.clone(),
        source,
    })?;

    let mut count = 0;
    for skill in bundled_skills() {
        let name = skill.relpath.to_string_lossy();
        let dst = skills_root.join(&skill.relpath);
        extract_bundled_skill(&name, &dst).map_err(unpack_io)?;
        count += 1;
    }
    Ok(UnpackReport {
        dest: skills_root,
        count,
    })
}

/// Maps the shared extract primitive's [`BootstrapError`] onto [`UnpackSkillsError`].
fn unpack_io(err: BootstrapError) -> UnpackSkillsError {
    match err {
        BootstrapError::Io { path, source } => UnpackSkillsError::Io { path, source },
        // The extract primitive never resolves a home anchor.
        BootstrapError::HomeUnset => UnpackSkillsError::HomeUnset,
    }
}
