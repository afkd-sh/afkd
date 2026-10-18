//! First-run config bootstrap (ADR-0020 §3/§4, ADR-0062 amendment, ADR-0075): seed the
//! default config into afkd's config directory and expose the compiled-in bundled skills.
//!
//! The repo's `skills/` tree and the default config template are **compiled into
//! the binary** (ADR-0020 §4), so afkd is self-contained — nothing need sit on disk
//! beside it. On every `run`, [`bootstrap_home`] seeds `~/.config/afkd/`:
//!
//! - the config is **fill-missing** (written only when absent, never overwritten);
//! - the user `~/.config/afkd/skills` tier (search root 2) is **not created** — afkd
//!   never creates, seeds, or overwrites it, so a user override there is safe. It exists
//!   only once something puts content in it (`afkd unpack-skills`, or the user by
//!   hand), and resolution simply skips it while it is absent.
//!
//! It seeds the **config** family only: afkd's state directory is created by its own
//! writers (the run lock's `create_dir_all`, the run-dir writer), so the
//! bootstrap never leaves an empty directory behind (ADR-0075).
//!
//! **Bundled skills are sourced from the binary (ADR-0062 amendment).** The persistent
//! `skills_system` reconcile tier is retired: bundled skills reach a run by
//! being extracted straight from the embed into the per-run scratch (a virtual
//! lowest-precedence search root, wired through [`EmbeddedSkills`]). A user who wants
//! to own the whole set runs `afkd unpack-skills`, which extracts every bundled skill
//! into `~/.config/afkd/skills`. So this module no longer reconciles/prunes a system
//! tier; it just seeds the config and provides the embed.
//!
//! This module owns that bootstrap concern; the directory vocabulary it seeds against
//! (`config_dir`, `ENTRY_FILENAME`) is the separate config-path concern that lives in
//! the sibling `crate::paths` module.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use afkd_engine::skills::BundledSkills;

use crate::paths::{anchor_unset, config_dir, Family, ENTRY_FILENAME, RETIRED_ENTRY_FILENAME};

/// The repo's bundled `skills/` tree, **compiled into the binary** (ADR-0020 §4).
/// `afkd-app` is `crates/app`, so the repo `skills/` is two levels up; this captures
/// the bundled skills tree (each a directory holding a `SKILL.md` plus its helper
/// scripts) as file *bytes* (not Unix modes — see [`extract_bundled_skill`]'s chmod
/// fix-up). Bundled skills are extracted from this embed on demand (per-run staging
/// or `afkd unpack-skills`, ADR-0062 amendment), so the binary is self-contained:
/// nothing need sit on disk beside it.
static BUNDLED_SKILLS: include_dir::Dir<'static> =
    include_dir::include_dir!("$CARGO_MANIFEST_DIR/../../skills");

/// The self-contained, commented config template (ADR-0020 §5), **compiled into the
/// binary** (ADR-0020 §4) from the asset co-located with this bootstrap. The
/// bootstrap writes it verbatim to `~/.config/afkd/daemon.afkd` when neither that file nor
/// a retired v1 `afkd.conf` is there.
pub(crate) const CONFIG_TEMPLATE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/default-config.afkd"
));

/// A first-run bootstrap failure (ADR-0020 §3). Bootstrap runs at the very top of
/// `run`, before any config load; a genuine I/O failure (a directory cannot be
/// created, a seed file cannot be written) aborts the run rather than proceeding to
/// load a config directory it just failed to seed, and no anchor at all (neither
/// `$AFKD_HOME`, nor `$XDG_CONFIG_HOME`, nor `$HOME`; ADR-0075) is likewise a failure (§2).
///
/// Like [`crate::paths::DefaultConfigPathError`], `$HOME`/home-path resolution is an **app**
/// concern, so this fault lives here beside [`bootstrap_home`]. It is `pub` and
/// implements [`std::error::Error`] so it propagates through the binary's `anyhow`
/// boundary and the CLI's render layer downcasts it onto the same config banner
/// (exit 1) — the CLI keeps zero `$HOME`/asset knowledge.
#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    /// No anchor is set — neither `$AFKD_HOME`, nor `$XDG_CONFIG_HOME`, nor `$HOME`
    /// (ADR-0075) — so afkd's config directory cannot be located to seed it. The message
    /// is the shared [`anchor_unset`] opening (all three vars, and the directory that
    /// could not be resolved) plus this fault's own tail, mirroring
    /// [`crate::paths::DefaultConfigPathError::HomeUnset`].
    #[error("{} to seed it", anchor_unset(Family::Config))]
    HomeUnset,
    /// A filesystem effect failed while seeding the config directory — creating it or
    /// writing a seed file. The offending `path` is carried so the operator knows
    /// exactly what could not be written.
    #[error("could not seed afkd's config directory at {}: {source}", path.display())]
    Io {
        /// The path whose creation/write failed.
        path: PathBuf,
        /// The underlying I/O fault.
        source: std::io::Error,
    },
}

/// Seed afkd's config directory `~/.config/afkd/` on every `run` (ADR-0020 §3,
/// ADR-0062 amendment, ADR-0075): ensure the directory itself and write the embedded
/// config template if absent (never overwriting an existing config, and never creating
/// the user's `skills` tier). It is idempotent — a second run on a seeded directory
/// writes nothing.
///
/// This is the `run`-only step (ADR-0020 §3 "why run only"): `validate`/`doctor`
/// are read-only diagnostics and never call it. `run` calls it **unconditionally**,
/// even when an explicit `[PATH]` is given (the positional overrides only the config
/// *location*, never whether the directory is seeded — ADR-0020 §9). It resolves
/// [`config_dir`] (`$AFKD_HOME`, else `$XDG_CONFIG_HOME`, else `$HOME`) and
/// delegates to `bootstrap_into`; no anchor at all is a [`BootstrapError::HomeUnset`].
/// The thin wrapper exists so the seeding logic is unit-testable against a temp
/// directory without mutating the process environment.
pub fn bootstrap_home() -> Result<(), BootstrapError> {
    let config_dir = config_dir().ok_or(BootstrapError::HomeUnset)?;
    bootstrap_into(&config_dir)
}

/// The testable core of [`bootstrap_home`]: perform the seeding against an explicit
/// config directory (so unit tests drive it against a `TempDir` rather than the process
/// environment).
///
/// In order (ADR-0020 §3, ADR-0062 amendment, ADR-0062 §13):
/// 1. `create_dir_all` for `<config dir>/` **only** — never the state or data
///    directories, which their own writers create (ADR-0075).
/// 2. Seed `<config dir>/daemon.afkd` with the embedded [`CONFIG_TEMPLATE`] iff
///    neither it nor a v1 `afkd.conf` ([`RETIRED_ENTRY_FILENAME`]) exists: an existing
///    file — edited/empty/malformed — is left untouched, and a home still holding a v1
///    config gets no starter config to run in its place, so its load fails naming
///    `daemon.afkd`.
///
/// The user tier `<config dir>/skills/` is **not** created (ADR-0062 §13): it is made
/// by whatever puts content in it — `afkd unpack-skills`, or the user dropping an
/// override by hand — never by the bootstrap, which would only ever leave it empty.
///
/// No skills are materialized here either: the persistent `skills_system` reconcile
/// tier is retired (ADR-0062 amendment). Bundled skills reach a run by being extracted
/// from the embed into the per-run scratch, and `afkd unpack-skills` writes the full
/// set into `~/.config/afkd/skills` on demand.
pub(crate) fn bootstrap_into(config_dir: &Path) -> Result<(), BootstrapError> {
    // 1. Ensure the config directory itself (create_dir_all is a no-op when present).
    create_dir_all(config_dir)?;

    // 2. Seed the config only when absent — never clobber the user's file.
    let config_path = config_dir.join(ENTRY_FILENAME);
    if !config_path.exists() && !config_dir.join(RETIRED_ENTRY_FILENAME).exists() {
        write_file(&config_path, CONFIG_TEMPLATE.as_bytes())?;
    }
    Ok(())
}

/// Extract the bundled skill named `name` (its embed `relpath`) as a flat unit into
/// `dst`, mode-preserving and **never overwriting** (ADR-0062 amendment). This is the
/// single materialization primitive shared by per-run staging (through
/// [`EmbeddedSkills::extract`]) and `afkd unpack-skills` (through [`crate::unpack_skills`]).
///
/// - **Never-overwrite:** if `dst` already exists, return `Ok(())` untouched — the
///   caller's already-staged/owned copy wins, mirroring `link_skill`'s guard.
/// - Otherwise, for each file in the skill, create its parents, write the embed
///   bytes, and re-apply the executable bit to `*.sh`/`*.py` helpers (ADR-0020 §4 —
///   `include_dir!` captures bytes, not modes).
///
/// A `name` the embed does not carry is a no-op `Ok(())` (resolution only extracts a
/// name the embed `contains`, so this is defensive). Every I/O fault maps to a
/// path-bearing [`BootstrapError::Io`].
pub(crate) fn extract_bundled_skill(name: &str, dst: &Path) -> Result<(), BootstrapError> {
    // Never overwrite an existing dest — the already-present copy is authoritative.
    if dst.exists() {
        return Ok(());
    }
    let rel = Path::new(name);
    let Some(skill) = bundled_skills().into_iter().find(|s| s.relpath == rel) else {
        return Ok(());
    };
    for file in &skill.files {
        let target = dst.join(&file.relpath);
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

/// The app's [`BundledSkills`] provider over the compiled-in embed (ADR-0062
/// amendment): the seam the engine's [`SkillPrep`](afkd_engine::skills::SkillPrep)
/// resolves and stages a bundled skill through, without the engine ever naming
/// `include_dir!`. A unit struct — the embed is a static.
#[derive(Debug)]
struct EmbeddedSkills;

impl BundledSkills for EmbeddedSkills {
    fn contains(&self, name: &str) -> bool {
        let rel = Path::new(name);
        bundled_skills().iter().any(|s| s.relpath == rel)
    }

    fn manifest(&self, name: &str) -> Option<String> {
        let rel = Path::new(name);
        let skill = bundled_skills().into_iter().find(|s| s.relpath == rel)?;
        let file = skill
            .files
            .iter()
            .find(|f| f.relpath == Path::new(SKILL_MANIFEST))?;
        Some(String::from_utf8_lossy(file.contents).into_owned())
    }

    fn extract(&self, name: &str, dst: &Path) -> std::io::Result<()> {
        // Map the path-bearing BootstrapError back to a bare io::Error at the engine
        // seam boundary (the engine's trait speaks io::Result); the extract failure is
        // logged-and-skipped there, so the path detail is not needed.
        extract_bundled_skill(name, dst).map_err(|err| match err {
            BootstrapError::Io { source, .. } => source,
            other => std::io::Error::other(other.to_string()),
        })
    }
}

/// The compiled-in bundled skills as a [`BundledSkills`] provider, for the wiring to
/// attach to a [`SkillPrep`](afkd_engine::skills::SkillPrep) as the lowest-precedence
/// virtual root (ADR-0062 amendment).
pub(crate) fn embedded_skills() -> Arc<dyn BundledSkills> {
    Arc::new(EmbeddedSkills)
}

/// A bundled skill located in the embed: its path relative to the embed root (e.g.
/// `telegram`) and every file it carries (each file's path relative to the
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
/// this tree — the bundled `telegram` is a flat leaf, not a nested skill).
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
        // destination is anchored under `<config dir>/skills/<relpath>/`.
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

/// Set mode `0o755` on `path` (ADR-0020 §4 executable-bit fix-up). On unix — this
/// workspace's target — it applies the bit via
/// [`PermissionsExt`](std::os::unix::fs::PermissionsExt), matching how the existing
/// `fs::copy` paths preserve a helper script's executable bit; on any non-unix target it
/// is a no-op (see the shim below), so [`extract_bundled_skill`]'s call site stays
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
/// [`extract_bundled_skill`]'s call site needs no `#[cfg]` and the crate compiles
/// on every target (this workspace targets unix, where the real impl above runs).
#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<(), BootstrapError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    /// The repo's `skills/` tree — the very directory [`BUNDLED_SKILLS`] embeds — so the
    /// two tests below can compare the embed against its source.
    fn repo_skills_root() -> PathBuf {
        PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../skills"))
    }

    /// The projection both sides of the parity go through: a skill's manifest plus its
    /// executable helpers, i.e. exactly the files production itself names
    /// ([`SKILL_MANIFEST`] and [`is_executable_helper`]). The embed captures *every* file
    /// under a skill dir, so an unprojected comparison would red on any untracked stray
    /// (a `__pycache__/*.pyc`, an editor swapfile) — incidental pinning, not a contract.
    fn projected(relpath: &Path) -> bool {
        relpath == Path::new(SKILL_MANIFEST) || is_executable_helper(relpath)
    }

    /// Each skill's projected file set, keyed by the skill's embed-relative path.
    fn embedded_projection() -> BTreeMap<String, BTreeSet<String>> {
        bundled_skills()
            .iter()
            .map(|skill| {
                let files = skill
                    .files
                    .iter()
                    .filter(|f| projected(&f.relpath))
                    .map(|f| f.relpath.to_string_lossy().to_string())
                    .collect();
                (skill.relpath.to_string_lossy().to_string(), files)
            })
            .collect()
    }

    /// The same projection over the repo tree on disk: every direct child of `skills/`
    /// holding a `SKILL.md` (the embed walk's own skill test), with its projected files.
    fn on_disk_projection() -> BTreeMap<String, BTreeSet<String>> {
        let root = repo_skills_root();
        let mut out = BTreeMap::new();
        for entry in std::fs::read_dir(&root).expect("the repo skills tree is readable") {
            let dir = entry.expect("a skills/ entry").path();
            if !dir.join(SKILL_MANIFEST).is_file() {
                continue;
            }
            let files = std::fs::read_dir(&dir)
                .expect("a skill dir is readable")
                .map(|f| f.expect("a skill file").file_name())
                .filter(|name| projected(Path::new(name)))
                .map(|name| name.to_string_lossy().to_string())
                .collect();
            let name = dir
                .strip_prefix(&root)
                .expect("under the skills root")
                .to_string_lossy()
                .to_string();
            out.insert(name, files);
        }
        out
    }

    #[test]
    fn bundled_skills_enumerates_exactly_the_repo_skills_tree() {
        // Parity over one datum, two surfaces: the compiled-in embed `bundled_skills()`
        // walks, and the `skills/` tree on disk it is generated from. Both go through the
        // same projection and are compared as whole maps — so adding a skill, dropping a
        // helper, or breaking the walk reds here, where a per-skill hand-listed assertion
        // would silently keep passing for everything it did not spell out.
        assert_eq!(
            embedded_projection(),
            on_disk_projection(),
            "the embedded skills tree and the repo `skills/` tree disagree. If you just \
             ADDED a file under `skills/`, the embed may simply be stale — `include_dir` \
             has no build script here, so a brand-new file does not always re-trigger the \
             macro; `touch crates/app/src/bootstrap.rs` and re-run before reading this as \
             a real drift.",
        );
    }

    #[test]
    fn every_bundled_skill_is_a_valid_manifest_with_executable_helpers() {
        // The validity bar for the WHOLE bundled set (ADR-0017 §2 / ADR-0020 §4), read
        // from the embed rather than a hand-listed subset of the disk tree: each skill's
        // `SKILL.md` opens with YAML frontmatter carrying a non-empty `description`, and
        // every helper the extractor will chmod +x already carries the bit in the repo.
        use std::os::unix::fs::PermissionsExt;

        let skills = bundled_skills();
        assert!(!skills.is_empty(), "the embed carries at least one skill");
        for skill in &skills {
            let name = skill.relpath.display();
            let manifest = skill
                .files
                .iter()
                .find(|f| f.relpath == Path::new(SKILL_MANIFEST))
                .unwrap_or_else(|| panic!("{name} has a {SKILL_MANIFEST}"));
            let text = std::str::from_utf8(manifest.contents)
                .unwrap_or_else(|_| panic!("{name}'s {SKILL_MANIFEST} is UTF-8"));
            assert!(
                text.starts_with("---"),
                "{name}'s {SKILL_MANIFEST} opens with frontmatter",
            );
            let frontmatter = text
                .trim_start_matches("---")
                .split("---")
                .next()
                .unwrap_or_else(|| panic!("{name} has a frontmatter block"));
            assert!(
                frontmatter.lines().any(|l| {
                    let l = l.trim_start();
                    l.starts_with("description:") && l.trim_end().len() > "description:".len()
                }),
                "{name}'s {SKILL_MANIFEST} declares a non-empty description",
            );

            // The mode is NOT embedded (the embed carries bytes only), so the bit is
            // asserted where it is authored: the repo tree the embed is generated from.
            let dir = repo_skills_root().join(&skill.relpath);
            let helpers: Vec<_> = skill
                .files
                .iter()
                .filter(|f| is_executable_helper(&f.relpath))
                .collect();
            assert!(!helpers.is_empty(), "{name} bundles at least one helper");
            for helper in helpers {
                let script = dir.join(&helper.relpath);
                let meta = std::fs::metadata(&script)
                    .unwrap_or_else(|e| panic!("{} is present: {e}", script.display()));
                assert_ne!(
                    meta.permissions().mode() & 0o111,
                    0,
                    "{} is executable",
                    script.display(),
                );
            }
        }
    }
}
