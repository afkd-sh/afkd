//! First-run config bootstrap: seed the default config into afkd's config directory, and
//! expose the bundled skills compiled into the binary. The config is written only when absent;
//! the user `skills` tier is never created, only skipped while absent, so an override there is
//! safe. Bundled skills reach a run by extraction from the embed into its scratch, or all at
//! once through `afkd unpack-skills`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use afkd_engine::skills::BundledSkills;

use crate::paths::{anchor_unset, config_dir, Family, ENTRY_FILENAME, RETIRED_ENTRY_FILENAME};

/// The repo's bundled `skills/` tree, compiled into the binary as file bytes, not modes (see
/// [`extract_bundled_skill`]'s chmod), so nothing need sit on disk beside it.
static BUNDLED_SKILLS: include_dir::Dir<'static> =
    include_dir::include_dir!("$CARGO_MANIFEST_DIR/../../skills");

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

/// Extracts the bundled skill `name` into `dst`, never overwriting an existing copy, and
/// re-apply the executable bit to `*.sh`/`*.py` helpers, since the embed holds bytes, not
/// modes. The one primitive per-run staging and `afkd unpack-skills` share.
pub(crate) fn extract_bundled_skill(name: &str, dst: &Path) -> Result<(), BootstrapError> {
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

/// The [`BundledSkills`] provider over the embed, so the engine never names `include_dir!`.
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
        // The engine's trait speaks `io::Result`, and logs and skips a failure.
        extract_bundled_skill(name, dst).map_err(|err| match err {
            BootstrapError::Io { source, .. } => source,
            other @ BootstrapError::HomeUnset => std::io::Error::other(other.to_string()),
        })
    }
}

/// The bundled skills as a provider, attached as the lowest-precedence virtual root.
pub(crate) fn embedded_skills() -> Arc<dyn BundledSkills> {
    Arc::new(EmbeddedSkills)
}

/// A bundled skill in the embed: its relative path and every file it carries.
pub(crate) struct BundledSkill<'a> {
    pub(crate) relpath: PathBuf,
    pub(crate) files: Vec<BundledFile<'a>>,
}

/// One file of a [`BundledSkill`]: its path in the skill and its bytes.
pub(crate) struct BundledFile<'a> {
    pub(crate) relpath: PathBuf,
    pub(crate) contents: &'a [u8],
}

/// Every bundled skill in the embed: each directory holding a `SKILL.md`, with all its files.
pub(crate) fn bundled_skills() -> Vec<BundledSkill<'static>> {
    let mut skills = Vec::new();
    collect_bundled_skills(&BUNDLED_SKILLS, &mut skills);
    skills
}

/// The marker filename of a skill directory, the same as the engine's.
const SKILL_MANIFEST: &str = "SKILL.md";

/// Appends every skill directory at or below `dir`; the walk does not descend past a skill,
/// since skills are leaves.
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

/// Every file beneath a skill `dir`, relative to `skill_root`, helper subdirectories included.
fn collect_skill_files<'a>(
    dir: &'a include_dir::Dir<'a>,
    skill_root: &Path,
    out: &mut Vec<BundledFile<'a>>,
) {
    for file in dir.files() {
        // Strip the skill root, so the destination anchors under `skills/<relpath>/`.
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

/// Whether `path` is a `*.sh` or `*.py` helper that needs the executable bit.
fn is_executable_helper(path: &Path) -> bool {
    matches!(path.extension().and_then(|e| e.to_str()), Some("sh" | "py"))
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

/// Sets mode `0o755` on `path`.
#[cfg(unix)]
fn set_executable(path: &Path) -> Result<(), BootstrapError> {
    use std::os::unix::fs::PermissionsExt;
    let perms = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(path, perms).map_err(|source| BootstrapError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// The non-unix no-op, so the call site needs no `#[cfg]`.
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
