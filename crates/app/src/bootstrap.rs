//! First-run home bootstrap (ADR-0020 §3/§4): materialize the compiled-in bundled
//! skills and seed config into the afkd user home.
//!
//! The repo's `skills/` tree and the default config template are **compiled into
//! the binary** (ADR-0020 §4), so afkd is self-contained — nothing need sit on disk
//! beside it. On the first `run`, [`bootstrap_home`] seeds `~/.afkd/`, **filling
//! only what is missing**, from those embedded assets. This module owns that one
//! bootstrap concern; the home-path vocabulary it seeds against (`home_dir`,
//! `AFKD_HOME_SUBDIR`, `CONFIG_FILENAME`, `SKILLS_SUBDIR_LEAF`) is the separate
//! config-path concern that lives in the sibling `crate::paths` module.

use std::path::{Path, PathBuf};

use crate::paths::{home_dir, AFKD_HOME_SUBDIR, CONFIG_FILENAME, SKILLS_SUBDIR_LEAF};

/// The repo's bundled `skills/` tree, **compiled into the binary** (ADR-0020 §4).
/// `afkd-app` is `crates/app`, so the repo `skills/` is two levels up; this
/// captures the bundled `trello` skill (its `SKILL.md`, `post_comment.py`,
/// and `list_comments.py`)
/// as file *bytes* (not Unix modes — see [`bootstrap_into`]'s chmod fix-up). The
/// bootstrap unpacks each skill from here into `~/.afkd/skills/` on first run, so
/// the binary is self-contained: nothing need sit on disk beside it.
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

/// Seed afkd's user home `~/.afkd/` on first run, **filling only what is
/// missing** (ADR-0020 §3): ensure the tree, write the embedded config template if
/// absent, and write each bundled skill whose destination directory does not yet
/// exist. It is idempotent and **strictly additive** — it never overwrites an
/// existing config or skill, even an edited or empty one.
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

/// The testable core of [`bootstrap_home`]: perform the §3 fill-missing seeding
/// against an explicit `home` (so unit tests drive it against a `TempDir` rather
/// than the process `$HOME`).
///
/// In order (each step idempotent and never-overwrite):
/// 1. `create_dir_all` for `<home>/.afkd/` and `<home>/.afkd/skills/`.
/// 2. Seed `<home>/.afkd/afkd.conf` with the embedded [`CONFIG_TEMPLATE`] iff
///    it does **not** already exist (an existing file — edited/empty/malformed — is
///    left untouched).
/// 3. Seed each bundled skill at **skill-directory granularity** (ADR-0020 §3,
///    mirroring ADR-0017's `link_skill` "never overwrites an existing leaf"): for
///    every skill in the embed (a directory holding a `SKILL.md`), if its
///    destination `<home>/.afkd/skills/<relpath>/` does not exist, write the whole
///    subtree there with `*.sh` helpers made executable (§4); if it exists, leave it
///    entirely untouched (no merge, no refresh).
pub(crate) fn bootstrap_into(home: &Path) -> Result<(), BootstrapError> {
    let afkd_home = home.join(AFKD_HOME_SUBDIR);
    let skills_root = afkd_home.join(SKILLS_SUBDIR_LEAF);
    // 1. Ensure the tree (create_dir_all is itself a no-op when present).
    create_dir_all(&skills_root)?;

    // 2. Seed the config only when absent — never clobber the user's file.
    let config_path = afkd_home.join(CONFIG_FILENAME);
    if !config_path.exists() {
        write_file(&config_path, CONFIG_TEMPLATE.as_bytes())?;
    }

    // 3. Seed each missing bundled skill, whole-or-nothing.
    for skill in bundled_skills() {
        let dest = skills_root.join(&skill.relpath);
        if dest.exists() {
            // The skill dir is already present — leave it entirely alone (no merge).
            continue;
        }
        write_skill(&dest, &skill)?;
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

/// Write a whole bundled skill subtree to `dest` (ADR-0020 §3), creating parent
/// directories as needed and re-applying the executable bit to helper scripts
/// (ADR-0020 §4 — `include_dir` captures bytes, not modes, so a `post_comment.py`
/// would otherwise be non-executable and the skill broken). Called only when `dest`
/// is confirmed absent, so it never overwrites.
fn write_skill(dest: &Path, skill: &BundledSkill) -> Result<(), BootstrapError> {
    for file in &skill.files {
        let target = dest.join(&file.relpath);
        if let Some(parent) = target.parent() {
            create_dir_all(parent)?;
        }
        write_file(&target, file.contents)?;
        if is_executable_helper(&target) {
            set_executable(&target)?;
        }
    }
    Ok(())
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

/// Set mode `0o755` on `path` (ADR-0020 §4 executable-bit fix-up). On unix — this
/// workspace's target — it applies the bit via
/// [`PermissionsExt`](std::os::unix::fs::PermissionsExt), matching how the existing
/// `fs::copy` paths preserve a helper script's executable bit; on any non-unix target it
/// is a no-op (see the shim below), so [`write_skill`]'s call site stays cfg-free and
/// the crate compiles on every target.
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
/// the executable-bit fix-up is simply a no-op here. It exists so [`write_skill`]'s
/// call site needs no `#[cfg]` and the crate compiles on every target (this workspace
/// targets unix, where the real impl above runs).
#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<(), BootstrapError> {
    Ok(())
}
