//! First-run home bootstrap (ADR-0020 §3/§4, ADR-0062): materialize the compiled-in
//! bundled skills and seed config into the afkd user home, across **two skill tiers**.
//!
//! The repo's `skills/` tree and the default config template are **compiled into
//! the binary** (ADR-0020 §4), so afkd is self-contained — nothing need sit on disk
//! beside it. On every `run`, [`bootstrap_home`] seeds `~/.afkd/`:
//!
//! - the config is **fill-missing** (written only when absent, never overwritten);
//! - the **override** tier `~/.afkd/skills` (search root 2) is only *ensured to
//!   exist* — afkd never seeds or overwrites it, so a user override there is safe;
//! - the **system** tier `~/.afkd/skills_system` (search root 3) is **reconciled**
//!   to the binary's embed on every run (ADR-0062 §3): write-if-diff, prune anything
//!   the embed no longer carries, and (re)drop an ownership marker. This is how a
//!   changed/removed bundled skill reaches the user and how bundled skills are
//!   refreshed without going stale.
//!
//! This module owns that one bootstrap concern; the home-path vocabulary it seeds
//! against (`home_dir`, `AFKD_HOME_SUBDIR`, `CONFIG_FILENAME`, `SKILLS_SUBDIR_LEAF`,
//! `SKILLS_SYSTEM_SUBDIR_LEAF`) is the separate config-path concern that lives in the
//! sibling `crate::paths` module.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::paths::{
    home_dir, AFKD_HOME_SUBDIR, CONFIG_FILENAME, SKILLS_SUBDIR_LEAF, SKILLS_SYSTEM_SUBDIR_LEAF,
};

/// The repo's bundled `skills/` tree, **compiled into the binary** (ADR-0020 §4).
/// `afkd-app` is `crates/app`, so the repo `skills/` is two levels up; this captures
/// the bundled skills tree (each a directory holding a `SKILL.md` plus its helper
/// scripts) as file *bytes* (not Unix modes — see [`reconcile_system_skills`]'s chmod
/// fix-up). The bootstrap reconciles this tree into `~/.afkd/skills_system/` on every
/// run (ADR-0062 §3), so the binary is self-contained: nothing need sit on disk
/// beside it.
static BUNDLED_SKILLS: include_dir::Dir<'static> =
    include_dir::include_dir!("$CARGO_MANIFEST_DIR/../../skills");

/// The self-contained, commented config template (ADR-0020 §5), **compiled into the
/// binary** (ADR-0020 §4) from the asset co-located with this bootstrap. The
/// bootstrap writes it verbatim to `~/.afkd/afkd.conf` when that file is absent.
pub(crate) const CONFIG_TEMPLATE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/default-config.conf"
));

/// A first-run bootstrap failure (ADR-0020 §3). Bootstrap runs at the very top of
/// `run`, before any config load; a genuine I/O failure (a directory cannot be
/// created, a seed file cannot be written) aborts the run rather than proceeding to
/// load a home it just failed to seed, and an unset home anchor (neither
/// `$AFKD_HOME` nor `$HOME`, ADR-0020 §9) is likewise a failure (§2).
///
/// Like [`crate::paths::DefaultConfigPathError`], `$HOME`/home-path resolution is an **app**
/// concern, so this fault lives here beside [`bootstrap_home`]. It is `pub` and
/// implements [`std::error::Error`] so it propagates through the binary's `anyhow`
/// boundary and the CLI's render layer downcasts it onto the same config banner
/// (exit 1) — the CLI keeps zero `$HOME`/asset knowledge.
#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    /// No home anchor is set — neither `$AFKD_HOME` nor `$HOME` (ADR-0020 §9) — so
    /// the `<home>/.afkd` home cannot be located to seed it. The message names BOTH
    /// vars and builds the home literal from the shared `AFKD_HOME_SUBDIR`, rather
    /// than re-spelling it, mirroring [`crate::paths::DefaultConfigPathError::HomeUnset`].
    #[error(
        "neither $AFKD_HOME nor $HOME is set to a non-empty path; cannot locate the \
         afkd home (<home>/{AFKD_HOME_SUBDIR}, where <home> is $AFKD_HOME or $HOME) \
         to seed it"
    )]
    HomeUnset,
    /// A filesystem effect failed while seeding the home — creating a directory or
    /// writing a seed file. The offending `path` is carried so the operator knows
    /// exactly what could not be written.
    #[error("could not seed the afkd home at {}: {source}", path.display())]
    Io {
        /// The path whose creation/write failed.
        path: PathBuf,
        /// The underlying I/O fault.
        source: std::io::Error,
    },
}

/// Seed afkd's user home `~/.afkd/` on every `run` (ADR-0020 §3, ADR-0062 §3):
/// ensure the tree, write the embedded config template if absent (never overwriting
/// an existing config or the user's override tier), and **reconcile** the afkd-owned
/// system-skills tier to the binary's embed. It is idempotent — an unchanged binary
/// makes no `skills_system` writes on a second run.
///
/// This is the `run`-only step (ADR-0020 §3 "why run only"): `validate`/`doctor`
/// are read-only diagnostics and never call it. `run` calls it **unconditionally**,
/// even when an explicit `[PATH]` is given (the positional overrides only the config
/// *location*, never whether the home is seeded — ADR-0020 §9). It resolves the home
/// anchor via `home_dir` (`$AFKD_HOME` if set, else `$HOME`; no XDG) and
/// delegates to `bootstrap_into`; an unset anchor is a [`BootstrapError::HomeUnset`].
/// The thin wrapper exists so the seeding logic is unit-testable against a temp home
/// without mutating the process environment.
pub fn bootstrap_home() -> Result<(), BootstrapError> {
    let home = home_dir().ok_or(BootstrapError::HomeUnset)?;
    bootstrap_into(&home)
}

/// The testable core of [`bootstrap_home`]: perform the seeding against an explicit
/// `home` (so unit tests drive it against a `TempDir` rather than the process
/// `$HOME`).
///
/// In order (ADR-0020 §3, ADR-0062 §3):
/// 1. `create_dir_all` for `<home>/.afkd/`, the override tier `<home>/.afkd/skills/`,
///    **and** the system tier `<home>/.afkd/skills_system/`. The override tier is
///    only *ensured to exist* here — it is never seeded (that split is ADR-0062 §3).
/// 2. Seed `<home>/.afkd/afkd.conf` with the embedded [`CONFIG_TEMPLATE`] iff
///    it does **not** already exist (an existing file — edited/empty/malformed — is
///    left untouched).
/// 3. **Reconcile** the system tier to the embed via [`reconcile_system_skills`]:
///    write-if-diff every bundled file, prune anything the embed no longer carries,
///    and (re)drop the ownership marker. This is the afkd-owned, refresh-on-every-run
///    tier (never the override tier), so a changed/removed bundled skill propagates.
pub(crate) fn bootstrap_into(home: &Path) -> Result<(), BootstrapError> {
    let afkd_home = home.join(AFKD_HOME_SUBDIR);
    let skills_root = afkd_home.join(SKILLS_SUBDIR_LEAF);
    let skills_system_root = afkd_home.join(SKILLS_SYSTEM_SUBDIR_LEAF);
    // 1. Ensure both skill tiers (create_dir_all is a no-op when present). The
    //    override tier is only ensured — never seeded or overwritten.
    create_dir_all(&skills_root)?;
    create_dir_all(&skills_system_root)?;

    // 2. Seed the config only when absent — never clobber the user's file.
    let config_path = afkd_home.join(CONFIG_FILENAME);
    if !config_path.exists() {
        write_file(&config_path, CONFIG_TEMPLATE.as_bytes())?;
    }

    // 3. Reconcile the afkd-owned system tier to the embed (ADR-0062 §3).
    reconcile_system_skills(&skills_system_root)?;

    // ADR-0062 §6: migration self-heal (deleting an unmodified old bundled copy from
    // the override tier so root 3 can serve it) is deliberately deferred — the tier
    // split ships first.
    Ok(())
}

/// Reconcile the afkd-owned system-skills tier at `root` to the compiled-in embed
/// (ADR-0062 §3). This is the tier's whole write path — idempotent and self-healing:
///
/// - **Write-if-diff:** for each file in every [`bundled_skills`] skill, its dest is
///   `root/<skill.relpath>/<file.relpath>`; write it **iff** absent or the on-disk
///   bytes differ from the embed, re-applying the executable bit to `*.sh`/`*.py`
///   helpers only when a write actually happened (so an unchanged file is left
///   entirely untouched — no rewrite, no chmod — and a second run makes no writes).
/// - **Prune:** delete every file under `root` that the embed no longer carries
///   (not in the desired set) and remove the directories that empties, so a bundled
///   skill removed from the binary disappears from disk. The ownership marker is
///   **whitelisted** (never pruned).
/// - **Marker:** (re)write the ownership marker at the tier root last, so a deleted
///   marker is always restored.
///
/// Every I/O fault maps to a path-bearing [`BootstrapError::Io`], aborting the run
/// (consistent with the ADR-0020 §3 bootstrap contract).
fn reconcile_system_skills(root: &Path) -> Result<(), BootstrapError> {
    // Write-if-diff every bundled file, collecting the desired dest paths for prune.
    let mut desired: HashSet<PathBuf> = HashSet::new();
    for skill in bundled_skills() {
        let skill_dest = root.join(&skill.relpath);
        for file in &skill.files {
            let target = skill_dest.join(&file.relpath);
            if let Some(parent) = target.parent() {
                create_dir_all(parent)?;
            }
            // Only touch the file when it is absent or diverges from the embed, so an
            // identical file keeps its mtime/inode (ADR-0062 §3 idempotency).
            if std::fs::read(&target).ok().as_deref() != Some(file.contents) {
                write_file(&target, file.contents)?;
                if is_executable_helper(&target) {
                    set_executable(&target)?;
                }
            }
            desired.insert(target);
        }
    }

    // The ownership marker lives at the tier root (never inside a skill dir), so it
    // is outside every skill subtree; the prune whitelists it explicitly and it is
    // rewritten last so a deleted marker is restored.
    let marker = root.join(SYSTEM_SKILLS_MARKER);
    prune_system_skills(root, &desired, &marker)?;
    write_file(&marker, SYSTEM_SKILLS_MARKER_BODY.as_bytes())?;
    Ok(())
}

/// Recursively delete every file under `dir` that is neither in `desired` nor the
/// whitelisted `marker`, then remove the directories those deletions emptied
/// (post-order, so a subtree collapses bottom-up). Never removes `dir` itself when
/// called at the tier root — the top-level call leaves `root` in place (only its now-
/// empty *children* are pruned). Maps each I/O fault to a path-bearing
/// [`BootstrapError::Io`].
fn prune_system_skills(
    dir: &Path,
    desired: &HashSet<PathBuf>,
    marker: &Path,
) -> Result<(), BootstrapError> {
    for entry in read_dir(dir)? {
        let entry = entry.map_err(|source| BootstrapError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|source| BootstrapError::Io {
            path: path.clone(),
            source,
        })?;
        if file_type.is_dir() {
            prune_system_skills(&path, desired, marker)?;
            remove_dir_if_empty(&path)?;
        } else if path != *marker && !desired.contains(&path) {
            remove_file(&path)?;
        }
    }
    Ok(())
}

/// A bundled skill located in the embed: its path relative to the embed root (e.g.
/// `trello`) and every file it carries (each file's path relative to the
/// skill dir, e.g. `SKILL.md`/`post_comment.py`, plus its embedded bytes).
pub(crate) struct BundledSkill<'a> {
    pub(crate) relpath: PathBuf,
    pub(crate) files: Vec<BundledFile<'a>>,
}

/// One file inside a [`BundledSkill`]: its path relative to the skill directory and
/// its embedded bytes.
pub(crate) struct BundledFile<'a> {
    pub(crate) relpath: PathBuf,
    pub(crate) contents: &'a [u8],
}

/// Enumerate every bundled skill in the embed (ADR-0020 §3/§4) — a *skill* is a
/// directory containing a `SKILL.md` manifest, named by the local [`SKILL_MANIFEST`]
/// const ("SKILL.md") which matches the engine's private `SKILL.md` manifest
/// convention (kept in lock-step with the engine's own resolution). Walks the
/// embedded tree recursively; for each directory that holds a `SKILL.md`, yields its
/// path relative to the embed root plus the full set of files beneath it. The walk is
/// done over the compiled-in [`include_dir::Dir`], so it touches no real filesystem.
pub(crate) fn bundled_skills() -> Vec<BundledSkill<'static>> {
    let mut skills = Vec::new();
    collect_bundled_skills(&BUNDLED_SKILLS, &mut skills);
    skills
}

/// The marker filename that identifies a skill directory, kept in lock-step with the
/// engine's `SKILL_MANIFEST` ("SKILL.md"). Named here so the embed walk uses the
/// same manifest convention the engine's resolution does.
const SKILL_MANIFEST: &str = "SKILL.md";

/// The ownership-marker filename dropped at the `skills_system` tier root (ADR-0062
/// §5): a hidden file whose very *name* warns that the directory is afkd-managed and
/// overwritten on every run. It sits at the tier root (never inside a skill dir) and
/// carries no `SKILL.md`, so [`bundled_skills`] and engine resolution already ignore
/// it; the prune step whitelists it explicitly so it is never deleted.
const SYSTEM_SKILLS_MARKER: &str = ".WARNING-afkd-will-override-all-changes-in-this-directory";

/// The plain-text body of the [`SYSTEM_SKILLS_MARKER`] file (ADR-0062 §5) — no em
/// dashes (a user-facing notice). It tells the reader the tree is afkd-managed and
/// points them at copying a skill up into the `~/.afkd/skills` override tier.
const SYSTEM_SKILLS_MARKER_BODY: &str = "\
This directory is managed by afkd. Every `afkd run` rewrites it to match the
installed afkd binary: files here are overwritten, and anything that is not part of
the current afkd release is deleted. Do not edit these skills; your changes will be
lost.

To customize a bundled skill, copy its whole directory up one level into
`~/.afkd/skills/` (your overrides). afkd never writes to `~/.afkd/skills`, and an
override there always wins over the copy here.
";

/// Recurse into `dir`, appending every skill directory (one holding a `SKILL.md`)
/// found at or below it. A skill dir's whole subtree is captured as its files; the
/// walk does not descend *past* a skill into nested sub-skills (skills are leaves in
/// this tree — the bundled `trello` is a flat leaf, not a nested skill).
fn collect_bundled_skills<'a>(dir: &'a include_dir::Dir<'a>, out: &mut Vec<BundledSkill<'a>>) {
    let is_skill = dir
        .files()
        .any(|f| f.path().file_name().and_then(|n| n.to_str()) == Some(SKILL_MANIFEST));
    if is_skill {
        let root = dir.path();
        let mut files = Vec::new();
        collect_skill_files(dir, root, &mut files);
        out.push(BundledSkill {
            relpath: root.to_path_buf(),
            files,
        });
        return;
    }
    for sub in dir.dirs() {
        collect_bundled_skills(sub, out);
    }
}

/// Gather every file beneath a skill `dir`, each as a path **relative to the skill
/// root** (`skill_root`) plus its embedded bytes — recursing into helper
/// subdirectories so the whole skill subtree is captured.
fn collect_skill_files<'a>(
    dir: &'a include_dir::Dir<'a>,
    skill_root: &Path,
    out: &mut Vec<BundledFile<'a>>,
) {
    for file in dir.files() {
        // `file.path()` is relative to the embed root; strip the skill root so the
        // destination is anchored under `<home>/.afkd/skills/<relpath>/`.
        let rel = file
            .path()
            .strip_prefix(skill_root)
            .unwrap_or(file.path())
            .to_path_buf();
        out.push(BundledFile {
            relpath: rel,
            contents: file.contents(),
        });
    }
    for sub in dir.dirs() {
        collect_skill_files(sub, skill_root, out);
    }
}

/// Whether `path` names a helper script (a `*.sh` or `*.py` file) that must carry
/// the executable bit (ADR-0020 §4). A `SKILL.md` is a normal file and is excluded.
fn is_executable_helper(path: &Path) -> bool {
    matches!(path.extension().and_then(|e| e.to_str()), Some("sh" | "py"))
}

/// `create_dir_all`, mapping any I/O fault to a [`BootstrapError::Io`] carrying the
/// offending `path` (ADR-0020 §3 structured failure). Idempotent: an existing dir is
/// a no-op, not an error.
fn create_dir_all(path: &Path) -> Result<(), BootstrapError> {
    std::fs::create_dir_all(path).map_err(|source| BootstrapError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Write `bytes` to `path`, mapping any I/O fault to a [`BootstrapError::Io`]
/// carrying the offending `path`.
fn write_file(path: &Path, bytes: &[u8]) -> Result<(), BootstrapError> {
    std::fs::write(path, bytes).map_err(|source| BootstrapError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// `read_dir`, mapping any I/O fault to a [`BootstrapError::Io`] carrying `path` —
/// the prune walk's directory-listing seam (ADR-0062 §3).
fn read_dir(path: &Path) -> Result<std::fs::ReadDir, BootstrapError> {
    std::fs::read_dir(path).map_err(|source| BootstrapError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Delete the file at `path`, mapping any I/O fault to a [`BootstrapError::Io`]
/// carrying the offending `path` — the prune step's file-removal seam.
fn remove_file(path: &Path) -> Result<(), BootstrapError> {
    std::fs::remove_file(path).map_err(|source| BootstrapError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Remove `path` **iff it is now empty** (checked by listing it first, so a still-
/// populated dir — one holding live skill files — is left in place rather than
/// erroring). Any I/O fault maps to a path-bearing [`BootstrapError::Io`].
fn remove_dir_if_empty(path: &Path) -> Result<(), BootstrapError> {
    if read_dir(path)?.next().is_none() {
        std::fs::remove_dir(path).map_err(|source| BootstrapError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

/// Set mode `0o755` on `path` (ADR-0020 §4 executable-bit fix-up). On unix — this
/// workspace's target — it applies the bit via
/// [`PermissionsExt`](std::os::unix::fs::PermissionsExt), matching how the existing
/// `fs::copy` paths preserve a helper script's executable bit; on any non-unix target it
/// is a no-op (see the shim below), so [`reconcile_system_skills`]'s call site stays
/// cfg-free and the crate compiles on every target.
#[cfg(unix)]
fn set_executable(path: &Path) -> Result<(), BootstrapError> {
    use std::os::unix::fs::PermissionsExt;
    let perms = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(path, perms).map_err(|source| BootstrapError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Non-unix no-op shim for [`set_executable`]: there is no unix mode bit to set, so
/// the executable-bit fix-up is simply a no-op here. It exists so
/// [`reconcile_system_skills`]'s call site needs no `#[cfg]` and the crate compiles
/// on every target (this workspace targets unix, where the real impl above runs).
#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<(), BootstrapError> {
    Ok(())
}
