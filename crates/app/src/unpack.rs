//! The `afkd unpack-skills` command (ADR-0062 amendment): bulk-unpack **all**
//! compiled-in bundled skills into `~/.config/afkd/skills`, so a user who wants to
//! inspect or modify them takes ownership of the whole set at once.
//!
//! This replaces the passive inspect path the retired persistent `skills_system`
//! reconcile tier used to provide: bundled skills now live only in the binary, so the
//! explicit unpack is how they reach a real directory a user can read and edit. The
//! unpacked copies land in the override tier (search root 2), which by construction
//! shadows the virtual bundled root — no resolution change, it just works.
//!
//! **git-clone semantics.** The target `~/.config/afkd/skills` must **not exist or be
//! empty**; a non-empty tier is refused so unpack never clobbers or mixes with
//! existing user skills. Exec bits are preserved (the shared
//! [`extract_bundled_skill`](crate::bootstrap::extract_bundled_skill) primitive
//! re-applies the helper bit), so unpacked helpers stay runnable.

use std::path::PathBuf;

use crate::bootstrap::{bundled_skills, extract_bundled_skill, BootstrapError};
use crate::paths::{anchor_unset, config_dir, Family, SKILLS_SUBDIR_LEAF};

/// The outcome of a successful [`unpack_skills`]: where the bundled skills were
/// written and how many were unpacked, so the CLI can print one confirmation line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpackReport {
    /// The tier the skills were unpacked into (`~/.config/afkd/skills`).
    pub dest: PathBuf,
    /// How many bundled skills were unpacked.
    pub count: usize,
}

/// A failure of [`unpack_skills`] (ADR-0062 amendment). Mirrors [`BootstrapError`]'s
/// shape (`pub`, [`std::error::Error`]) so the CLI downcasts it onto the same
/// config-fault render path — the CLI keeps zero `$HOME`/asset knowledge.
#[derive(Debug, thiserror::Error)]
pub enum UnpackSkillsError {
    /// No anchor is set — neither `$AFKD_HOME`, nor `$XDG_CONFIG_HOME`, nor `$HOME`
    /// (ADR-0075) — so the `~/.config/afkd/skills` target cannot be located. Message is
    /// the shared [`anchor_unset`] opening plus this fault's own tail, mirroring
    /// [`BootstrapError::HomeUnset`].
    #[error(
        "{} to unpack the bundled skills into its {SKILLS_SUBDIR_LEAF}/",
        anchor_unset(Family::Config)
    )]
    HomeUnset,
    /// The target `~/.config/afkd/skills` already exists and is **not empty** — git-clone
    /// semantics refuse to unpack into it, so an existing user tier is never clobbered
    /// or mixed with. The offending `path` is named.
    #[error(
        "refusing to unpack: {} already exists and is not empty; unpack-skills only \
         writes into an absent or empty skills directory (move or clear it first)",
        path.display()
    )]
    TargetNotEmpty {
        /// The non-empty target directory.
        path: PathBuf,
    },
    /// A filesystem effect failed while unpacking — creating the tier or writing a
    /// bundled file. The offending `path` is carried.
    #[error("could not unpack the bundled skills into {}: {source}", path.display())]
    Io {
        /// The path whose creation/write failed.
        path: PathBuf,
        /// The underlying I/O fault.
        source: std::io::Error,
    },
}

/// Unpack **every** compiled-in bundled skill into `~/.config/afkd/skills` (ADR-0062
/// amendment, ADR-0075), with git-clone semantics: the target must be absent or empty,
/// else [`UnpackSkillsError::TargetNotEmpty`]. Resolves afkd's config directory via
/// [`config_dir`] (no anchor ⇒ [`UnpackSkillsError::HomeUnset`]), ensures the tier, and
/// extracts each bundled skill flat under `skills/<relpath>` (exec bits preserved).
///
/// Unlike the run bootstrap it does **not** seed config or touch anything else — it
/// is the one explicit, user-invoked ownership path for the bundled set. Returns the
/// dest and the count on success.
pub fn unpack_skills() -> Result<UnpackReport, UnpackSkillsError> {
    let config_dir = config_dir().ok_or(UnpackSkillsError::HomeUnset)?;
    let skills_root = config_dir.join(SKILLS_SUBDIR_LEAF);

    // git-clone semantics: refuse a target that exists and holds any entry, so unpack
    // never clobbers or mixes with an existing user tier. Absent or empty ⇒ proceed.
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

/// Map a bootstrap-layer [`BootstrapError`] (raised by the shared extract primitive)
/// onto the unpack-facing [`UnpackSkillsError`], carrying the offending path through.
fn unpack_io(err: BootstrapError) -> UnpackSkillsError {
    match err {
        BootstrapError::Io { path, source } => UnpackSkillsError::Io { path, source },
        // The extract primitive never resolves a home anchor, so this is unreachable
        // in practice; map it defensively rather than panic.
        BootstrapError::HomeUnset => UnpackSkillsError::HomeUnset,
    }
}
