//! The pure skill-preparation step (ADR-0017 §5/§6, **Revision 2026-06-24**):
//! resolve named skills to directories, **stage** each as a flat entry under the
//! run's scratch plugin area, and grant the resolved dir reachable **read-only**.
//!
//! Vendor-blind and OS-free: resolution walks the search roots through the
//! [`FileSystem`] seam (never `std::fs`), and the one vendor-specific input — the
//! relative subdir, **beneath the run's scratch**, a worker stages its skills into
//! — arrives as an **opaque relative path** assembled by the wiring ([`SkillPrep`]).
//! This module names no `.claude` literal, no `plugin.json`, no `--plugin-dir`, and
//! no OS API; it is unit-tested against a fake [`FileSystem`].
//!
//! **Where skills land (ADR-0019 §2/§5).** afkd never writes into the project's
//! tracked tree or a `.claude/` directory. The staged skills live under the run's
//! `.afkd/` **scratch** area, as a plugin the vendor CLI is pointed at. The engine
//! stages the resolved dirs flat under `<scratch>/<staging-subdir>/skills/`; the
//! provider owns the plugin manifest + the launch flag (it knows the staged path as
//! a vendor-blind value on the [`WorkerTask`](crate::worker::WorkerTask)).
//!
//! **Flat staging + name flattening (Revision §3).** A `--plugin-dir` plugin
//! discovers skills only as **direct** children of `skills/` (`skills/<name>/SKILL.md`);
//! a nested `skills/a/b/SKILL.md` is ignored. So a namespaced config name like
//! `code/review` is **flattened** to one staged segment, `code-review`
//! (`/` → `-`). Kebab-case (`-`) is the only legal Claude Code plugin/skill name
//! separator — underscores are rejected — so the staged folder must use it
//! (ADR-0021). The config-facing `skills code/review` spelling is unchanged; the
//! flatten is an internal transform.
//!
//! **The flatten is non-injective — collisions are detected, not silent.** Mapping
//! both `/` and `\` to `-` means distinct names can flatten to the **same** staged
//! segment within one agent's skill set: `a/b`, `a\b`, and a literal `a-b` all
//! flatten to `a-b`. These collisions are **more probable** than the old `__` ones,
//! because real skill names legitimately contain hyphens (`a-b` is a natural name,
//! `a__b` was contrived). That is the deliberate cost of conforming to kebab-case;
//! there is no legal separator char other than `-`, so it cannot be dodged by
//! picking another. Pinned behavior (Revision §3, the flatten transform pinned
//! when built): the **first** colliding name in list/search order is staged and the
//! later one is **skipped with a loud warning** that names both skill names and the
//! shared segment — a config smell worth surfacing. This is deliberately distinct
//! from the benign never-overwrite case (a skill already present in the working
//! tree), which is silent. The read-only **grant** still covers *every* resolved dir
//! (grants do not collide — only the single staged plugin symlink does), so the
//! later skill is reachable read-only even though its plugin entry was dropped.
//!
//! The shape mirrors the established grant ownership: `skills` is a typed core
//! [`Agent`](afkd_config::Agent) fact (like `timeout`), the resolution is pure
//! logic the engine owns, and the resolved dirs join the existing granted set the
//! interpreter assembles at the `run_agent` chokepoint — flowing through the
//! unchanged [`WorkerTask`](crate::worker::WorkerTask).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::context::RunContext;
use crate::filesystem::FileSystem;

/// The manifest file whose presence marks a directory as a resolvable skill
/// (ADR-0017 §2/§5): a hit is `<root>/<name>/SKILL.md`.
const SKILL_MANIFEST: &str = "SKILL.md";

/// The `SKILL.md` frontmatter key a skill declares its host executables under
/// (ADR-0044): an inline flow-list of program names, e.g.
/// `requires-executables: [python3, git]`. Absent ⇒ the skill declares no
/// executables (silence by omission, mirroring `DeclaresHostNeeds`).
const REQUIRES_EXECUTABLES_KEY: &str = "requires-executables";

/// The flat directory, beneath a worker's staging subdir, that holds the staged
/// skills (Revision §3). A `--plugin-dir` plugin discovers skills as direct
/// children of `skills/`, so the staged layout is `<staging-subdir>/skills/<flat>`.
///
/// `skills` is the engine's own domain word (the `skills` config key, ADR-0017 §3),
/// not a vendor token: the engine owns the flat `skills/<flat>` staging layout while
/// the provider owns the plugin manifest + the launch flag (Revision §2/§4/§8).
const STAGED_SKILLS_DIR: &str = "skills";

/// Flatten a (possibly namespaced) skill name to a single staged segment
/// (Revision §3): each path separator becomes `-`, so `code/review` stages as
/// `code-review` and `review` stages unchanged. Kebab-case (`-`) is the only legal
/// Claude Code plugin/skill name separator (ADR-0021). The config-facing spelling is
/// untouched; this is an internal transform so a namespaced name becomes one flat
/// plugin skill (a `--plugin-dir` plugin cannot nest skills).
///
/// **Non-injective by design.** Both `/` and `\` map to `-`, so distinct names can
/// produce the **same** segment (`a/b`, `a\b`, and a literal `a-b` all → `a-b`).
/// These collisions are **more probable** than the old `__` ones, since real skill
/// names legitimately contain hyphens (`a-b` is a natural name), but `-` is the only
/// legal separator so the cost cannot be dodged by picking another char. A flattened
/// segment is acceptable for an internal scratch-dir name (the addressing form is
/// cosmetic for a headless worker — skills auto-surface by `description`), **but a
/// collision must never silently drop a skill.** [`prepare_skills`] therefore
/// detects same-segment collisions within one agent's set, stages the first and
/// warns-and-skips the later (see the module doc). Keep this readable: do not make it
/// injective just to dodge that detection — the loud collision warning is the contract.
fn flatten_name(name: &str) -> String {
    name.replace(['/', '\\'], "-")
}

/// The skill-preparation configuration injected into the interpreter (ADR-0017
/// §4/§8, Revision §2), assembled by the wiring the same way the interpreter
/// receives its `FileSystem`, workflows, and agents.
///
/// It carries the two inputs the engine cannot name itself: the ordered search
/// **roots** under which a skill name resolves (call-site constants the wiring
/// spells, ADR-0017 §5 — the engine is spelling-independent), and the
/// `kind → staging-subdir` map declared by each worker provider (Revision §2) —
/// the **opaque relative path** beneath the run's scratch where a worker stages
/// its skills (a plugin the vendor CLI is pointed at). A worker kind absent from
/// the map declares no skills concept, so skill staging is a **no-op** for its
/// agents (silence by omission).
///
/// Note: `SkillPrep` is a newly added public type — the
/// "skill-preparation config" named for what it does (it prepares skills), not a
/// pattern-noun. Injected into the interpreter like the other registries. Its
/// `kind → staging-subdir` map replaces the old `kind → discovery-subdir` map: the
/// path is now **beneath scratch** (ADR-0019), not beneath the working dir.
#[derive(Debug, Clone, Default)]
pub struct SkillPrep {
    /// The ordered roots a skill name is resolved under (ADR-0017 §5): the
    /// project-local `.afkd/skills` then the user-home `.afkd/skills` — first hit
    /// wins. (Bundled skills are seeded INTO the user-home root by the first-run
    /// bootstrap, ADR-0020 §3, so they reach resolution there rather than as a separate
    /// root.) Spelled by the wiring as call-site constants; this module only walks them
    /// in order.
    roots: Vec<PathBuf>,
    /// Each worker kind's staging subdir (Revision §2): the opaque relative path,
    /// beneath the run's **scratch**, a worker of that kind stages skills into. A
    /// kind absent here has no skills concept (staging is a no-op).
    staging_subdirs: HashMap<String, PathBuf>,
}

impl SkillPrep {
    /// Build a skill-prep config from the ordered search `roots` and the
    /// `kind → staging-subdir` map (Revision §2, ADR-0017 §4/§5/§8).
    pub fn new(roots: Vec<PathBuf>, staging_subdirs: HashMap<String, PathBuf>) -> Self {
        Self {
            roots,
            staging_subdirs,
        }
    }

    /// The staging subdir a worker of `kind` stages its skills into (beneath the
    /// run's scratch), or `None` when the kind declared none (skill staging is then
    /// a no-op for its agents).
    pub fn staging_subdir(&self, kind: &str) -> Option<&Path> {
        self.staging_subdirs.get(kind).map(PathBuf::as_path)
    }

    /// Resolve each name in `skills` to a directory by searching the configured
    /// roots **in order**, first hit wins (ADR-0017 §5).
    ///
    /// A hit is a root under which `<root>/<name>/SKILL.md` exists (probed through
    /// the [`FileSystem`] seam). A name is a **relative path**, single-segment
    /// (`review`) or namespaced (`code/review`), joined under each root. A name
    /// that resolves nowhere is **silently dropped** — never fatal. The result
    /// pairs each resolved name with its resolved directory (`<root>/<name>`), in
    /// the input order of the names that resolved.
    pub fn resolve(&self, skills: &[String], fs: &dyn FileSystem) -> Vec<ResolvedSkill> {
        skills
            .iter()
            .filter_map(|name| self.resolve_one(name, fs))
            .collect()
    }

    /// Resolve one skill `name` against the roots in order; `None` if it resolves
    /// nowhere (silently dropped, never fatal).
    fn resolve_one(&self, name: &str, fs: &dyn FileSystem) -> Option<ResolvedSkill> {
        let rel = Path::new(name);
        for root in &self.roots {
            let dir = root.join(rel);
            if fs.exists(&dir.join(SKILL_MANIFEST)) {
                return Some(ResolvedSkill {
                    name: name.to_string(),
                    dir,
                });
            }
        }
        None
    }
}

/// One resolved skill: the name as written (a relative path) and the directory it
/// resolved to (`<root>/<name>`), ready to be staged flat under the scratch plugin
/// and granted reachable read-only (ADR-0017 §6, Revision §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSkill {
    /// The skill name as written, a relative path (single-segment or namespaced).
    pub name: String,
    /// The directory the name resolved to under a search root.
    pub dir: PathBuf,
}

/// The host executables a resolved skill declares in its `SKILL.md` frontmatter
/// (ADR-0044): the program names under the [`REQUIRES_EXECUTABLES_KEY`] inline
/// flow-list, each of which must resolve on `PATH` at run time. Read through the
/// [`FileSystem`] seam (never `std::fs`), matching this module's vendor-blind /
/// OS-free discipline, and **read-only** — it stages nothing, so it does not
/// disturb the hermeticity of a build-time probe.
///
/// The frontmatter block is sliced the same way the app slices a bundled skill's
/// (`---` fence to the next `---`), so the one-line convention is shared, not
/// reinvented. The value is the pinned inline-list shape `[a, b, c]`; nothing else
/// is recognised.
///
/// - **Absent field ⇒ `Ok(vec![])`** — a skill that needs no executable declares
///   none. An empty list (`[]`) is likewise no declared executables.
/// - **Present but unparseable ⇒ `Err(ManifestError)`** (strict-prop stance,
///   consistent with the DSL): a missing bracket or an empty program token is a
///   malformed manifest, surfaced with the skill dir and a one-line reason so the
///   caller can map it onto its own config error.
pub fn declared_executables(dir: &Path, fs: &dyn FileSystem) -> Result<Vec<String>, ManifestError> {
    let manifest = dir.join(SKILL_MANIFEST);
    let text = fs.read(&manifest).map_err(|err| ManifestError {
        dir: dir.to_path_buf(),
        problem: format!("could not read {SKILL_MANIFEST}: {err}"),
    })?;
    // The value after `requires-executables:` in the frontmatter block, or `None`
    // when the field is absent (the common case — most skills declare nothing).
    let Some(value) = frontmatter_block(&text).lines().find_map(|line| {
        line.trim()
            .strip_prefix(REQUIRES_EXECUTABLES_KEY)?
            .strip_prefix(':')
            .map(str::trim)
    }) else {
        return Ok(Vec::new());
    };
    parse_inline_list(dir, value)
}

/// Slice a manifest's leading `---`-fenced frontmatter block (the text between the
/// opening fence and the next `---`), mirroring the app-side bundled-skill slicing
/// so the convention is shared. A manifest with no fence yields its text up to the
/// first `---` (harmless — the key simply will not be found there).
fn frontmatter_block(text: &str) -> &str {
    text.trim_start_matches("---")
        .split("---")
        .next()
        .unwrap_or("")
}

/// Parse a `requires-executables` value as the pinned inline flow-list `[a, b, c]`
/// into trimmed, non-empty program names (ADR-0044). An empty list (`[]`) is a
/// valid empty declaration; a missing bracket or an empty comma-token is a
/// [`ManifestError`] (strict-prop).
fn parse_inline_list(dir: &Path, value: &str) -> Result<Vec<String>, ManifestError> {
    let malformed = |problem: String| ManifestError {
        dir: dir.to_path_buf(),
        problem,
    };
    let inner = value
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .ok_or_else(|| {
            malformed(format!(
                "`{REQUIRES_EXECUTABLES_KEY}` must be an inline list like `[python3, git]`, got `{value}`"
            ))
        })?;
    let inner = inner.trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut programs = Vec::new();
    for token in inner.split(',') {
        let program = token.trim();
        if program.is_empty() {
            return Err(malformed(format!(
                "`{REQUIRES_EXECUTABLES_KEY}` has an empty program name in `{value}`"
            )));
        }
        programs.push(program.to_string());
    }
    Ok(programs)
}

/// A malformed skill manifest (ADR-0044): the `requires-executables` field is
/// present but its value could not be parsed. Carries the skill `dir` and a
/// one-line `problem` so the app can map it onto its own config error, naming the
/// offending skill. A **read** failure of the manifest is reported the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestError {
    dir: PathBuf,
    problem: String,
}

impl ManifestError {
    /// The skill directory whose manifest was malformed.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The one-line reason the manifest could not be read as declared data.
    pub fn problem(&self) -> &str {
        &self.problem
    }
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "skill {}: {}", self.dir.display(), self.problem)
    }
}

impl std::error::Error for ManifestError {}

/// The directories a skill-prep step contributes at the `run_agent` chokepoint
/// (ADR-0017 §6, Revision §1/§2): the resolved skill dirs are each reachable
/// **and** a **read-only carve-out** (so a confined agent can read and run a
/// shared/bundled skill but cannot mutate it), and the **staged plugin dir** under
/// scratch is handed to the provider so it can point the vendor CLI at it. The
/// plugin dir is already under scratch (read-write reachable), so it needs no extra
/// grant — but it is returned so the provider can emit its launch flag + manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillGrants {
    /// Resolved skill dirs to make reachable (appended to the task's granted dirs).
    pub reachable: Vec<PathBuf>,
    /// The same dirs, forced **read-only** (appended to the task's read-only
    /// carve-outs) — reachable but not writable (ADR-0015 §6 reuse).
    pub read_only: Vec<PathBuf>,
    /// The staged plugin dir under scratch (`<scratch>/<staging-subdir>`), or
    /// `None` when nothing was staged (no skills, or a kind with no staging subdir).
    /// Handed to the provider on the [`WorkerTask`](crate::worker::WorkerTask) as a
    /// vendor-blind value: the engine knows it staged skills there, not that it is a
    /// "plugin". The provider owns the manifest + the launch flag (Revision §2/§4).
    pub staging_dir: Option<PathBuf>,
}

/// Prepare an agent's skills at the `run_agent` chokepoint (ADR-0017 §6, Revision
/// §1/§2/§3): resolve each name, **stage** the resolved dir flat under the run's
/// scratch plugin area, and return the dirs to **grant reachable read-only** plus
/// the staged plugin dir.
///
/// For each resolved skill of a worker whose `kind` declares a staging subdir:
/// 1. `link_skill` it as a **unit** into `<scratch>/<staging-subdir>/skills/<flat>`
///    (the flat name with `/` → `-`; creating missing parents; `link_skill`
///    **never overwrites** an existing leaf, so a skill already staged under that
///    flat name wins). The staging dir is under **scratch**, never under
///    `working_dir`, never `.claude/` (ADR-0019 §2/§5).
/// 2. Add the resolved dir to the returned [`SkillGrants`] — reachable **and**
///    read-only (ADR-0015 §6 carve-out reuse).
/// 3. A link that cannot be made is **logged and skipped** — never fatal.
///
/// **Flatten collisions are loud, not silent (Revision §3).** `flatten_name` is
/// non-injective, so two distinct resolved names can map to the same staged segment
/// within this one set (e.g. `a/b` and `a\b` → `a-b`). The **first** name to claim a
/// segment is staged; a later name claiming the **same** segment is **skipped with a
/// warning** that names both skills and the shared segment (a config smell). The
/// later skill is still **granted reachable read-only** — grants do not collide, only
/// the single plugin symlink does — so the agent can reach its dir, just not under a
/// distinct plugin entry. This is distinct from step 1's benign never-overwrite (a
/// skill already present in the working tree), which stays silent.
///
/// When at least one skill resolved, the staged plugin dir
/// (`<scratch>/<staging-subdir>`) is returned in [`SkillGrants::staging_dir`] for
/// the provider to point the vendor CLI at. A `kind` with no staging subdir (no
/// skills concept) is a **no-op**: empty grants, no staging dir. Inside a worktree
/// body the scratch is still the run's scratch (outside the worktree copy), so the
/// plugin stages there — never in the copy's `.claude/`.
pub fn prepare_skills(
    prep: &SkillPrep,
    worker_kind: &str,
    skills: &[String],
    ctx: &RunContext,
    fs: &dyn FileSystem,
) -> SkillGrants {
    let scratch_dir = ctx.scratch_dir.as_path();
    // Silence by omission: a worker that declared no staging subdir has no skills
    // concept, so there is nothing to stage or grant.
    let Some(subdir) = prep.staging_subdir(worker_kind) else {
        return SkillGrants::default();
    };
    let mut grants = SkillGrants::default();
    // The plugin dir lives under the run's scratch (ADR-0019 §2/§5), and the staged
    // skills are flat direct children of its `skills/` dir (Revision §3).
    let plugin_dir = scratch_dir.join(subdir);
    let staged_skills_dir = plugin_dir.join(STAGED_SKILLS_DIR);
    // Which name first claimed each flat staged segment, so a later name that flattens
    // to the SAME segment is detected (the flatten is non-injective) and skipped loudly
    // rather than silently lost to the never-overwrite rule (Revision §3).
    let mut claimed: HashMap<String, String> = HashMap::new();
    for resolved in prep.resolve(skills, fs) {
        // Stage the whole resolved dir as a unit, FLAT, under the (flattened) name.
        // A namespaced `code/review` becomes one staged segment `code-review`
        // (Revision §3). A failure is logged and skipped — never fatal (ADR-0017
        // §6) — but the dir is still granted so an already-staged sibling remains
        // reachable.
        let flat = flatten_name(&resolved.name);
        // Detect a within-set flatten collision: a distinct earlier name already
        // staged this exact segment. Keep the first, skip-with-warning the later — a
        // config smell, distinct from the benign never-overwrite below. The grant is
        // still added (grants do not collide), so the dir stays reachable read-only.
        if let Some(first) = claimed.get(&flat) {
            if *first != resolved.name {
                log_flatten_collision(ctx, first, &resolved.name, &flat);
                grants.reachable.push(resolved.dir.clone());
                grants.read_only.push(resolved.dir);
                continue;
            }
        } else {
            claimed.insert(flat.clone(), resolved.name.clone());
        }
        let dst = staged_skills_dir.join(&flat);
        if let Err(err) = fs.link_skill(&resolved.dir, &dst) {
            // Best-effort: a link that cannot be made does not stop the run.
            log_link_failure(ctx, &resolved, &dst, &err);
        }
        // Grant the resolved dir reachable AND read-only (ADR-0017 §6 / ADR-0015 §6
        // carve-out reuse): the symlink target lives outside the working tree, so a
        // confined agent could not otherwise traverse it; read-only means it cannot
        // mutate a shared or bundled skill (a read-only script is still executable).
        grants.reachable.push(resolved.dir.clone());
        grants.read_only.push(resolved.dir);
    }
    // Hand the provider the staged plugin dir only when something was staged, so a
    // run that resolves no skill leaves the provider with nothing to point at.
    if !grants.reachable.is_empty() {
        grants.staging_dir = Some(plugin_dir);
    }
    grants
}

/// Log a non-fatal skill-link failure (ADR-0017 §6). Factored out so the
/// best-effort policy is in one place; the engine performs no other I/O here.
///
/// Routed through the run's [`LogSink`](crate::log::LogSink) on `ctx` (ADR-0027), not a
/// raw `eprintln!`: this fires on the per-fire skill-prepare path, which in interactive
/// mode runs inside `ratatui`'s alternate screen — a raw stderr write would corrupt the
/// frame. The default console sink prints it byte-for-byte (the old `eprintln!` line +
/// newline); an interactive sink captures it into the service's scrollback.
fn log_link_failure(ctx: &RunContext, resolved: &ResolvedSkill, dst: &Path, err: &std::io::Error) {
    ctx.log_diagnostic(&format!(
        "skill '{}' from {} could not be staged into {}: {err} (skipped)",
        resolved.name,
        resolved.dir.display(),
        dst.display(),
    ));
}

/// Log a within-set flatten collision (Revision §3): two distinct skill names flatten
/// to the same staged segment. Named loudly (both names + the shared segment) because
/// it is a config smell — distinct from the silent benign never-overwrite. The `kept`
/// name was staged; the `dropped` name is skipped (but still granted reachable).
///
/// Routed through the run's [`LogSink`](crate::log::LogSink) on `ctx` (ADR-0027), not a
/// raw `eprintln!`, for the same alternate-screen reason as [`log_link_failure`].
fn log_flatten_collision(ctx: &RunContext, kept: &str, dropped: &str, segment: &str) {
    ctx.log_diagnostic(&format!(
        "skill '{dropped}' flattens to the same staged name '{segment}' as skill '{kept}' \
         (already staged): '{dropped}' is not staged as a plugin skill, though it stays \
         reachable - rename one to avoid the collision (skipped)",
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::RunToken;
    use crate::testutil::MockFs;
    use std::collections::HashMap;

    /// A run context whose scratch dir is `/scratch/run1` — the staging anchor the
    /// chokepoint stages skills under. The log sink is the default console sink (the
    /// diagnostics in the link-failure / collision tests print harmlessly).
    fn ctx() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
    }

    /// A skill-prep config over the given ordered roots, declaring one worker kind
    /// (`w`) whose staging subdir is `stage-here` — an opaque relative path beneath
    /// scratch (this module never names `.claude` or `plugin.json`).
    fn prep(roots: &[&str]) -> SkillPrep {
        let mut map = HashMap::new();
        map.insert("w".to_string(), PathBuf::from("stage-here"));
        SkillPrep::new(roots.iter().map(PathBuf::from).collect(), map)
    }

    /// Plant a resolvable skill (its `SKILL.md`) under `<root>/<name>` in the mock.
    fn plant(fs: &MockFs, root: &str, name: &str) {
        fs.touch(format!("{root}/{name}/SKILL.md"));
    }

    #[test]
    fn flatten_name_collapses_namespaces_to_one_segment() {
        // `/` → `-`; a single-segment name is unchanged; nested separators each map.
        assert_eq!(flatten_name("review"), "review");
        assert_eq!(flatten_name("code/review"), "code-review");
        assert_eq!(flatten_name("a/b/c"), "a-b-c");
    }

    #[test]
    fn resolve_first_root_wins() {
        // The same name resolves under two roots; the FIRST root in order wins.
        let fs = MockFs::new();
        plant(&fs, "/root1", "review");
        plant(&fs, "/root2", "review");
        let resolved = prep(&["/root1", "/root2"]).resolve(&["review".into()], &fs);
        assert_eq!(
            resolved,
            vec![ResolvedSkill {
                name: "review".into(),
                dir: PathBuf::from("/root1/review"),
            }]
        );
    }

    #[test]
    fn resolve_falls_through_to_a_later_root() {
        // Absent in root1, present in root2: it resolves to root2.
        let fs = MockFs::new();
        plant(&fs, "/root2", "review");
        let resolved = prep(&["/root1", "/root2"]).resolve(&["review".into()], &fs);
        assert_eq!(resolved[0].dir, PathBuf::from("/root2/review"));
    }

    #[test]
    fn resolve_namespaced_name_joins_under_root() {
        // A namespaced name is a relative path joined under each root and probed for
        // its SKILL.md at the nested location (resolution is unchanged; only staging
        // flattens).
        let fs = MockFs::new();
        plant(&fs, "/root1", "code/review");
        let resolved = prep(&["/root1"]).resolve(&["code/review".into()], &fs);
        assert_eq!(
            resolved,
            vec![ResolvedSkill {
                name: "code/review".into(),
                dir: PathBuf::from("/root1/code/review"),
            }]
        );
    }

    #[test]
    fn resolve_requires_a_skill_manifest() {
        // A directory present WITHOUT SKILL.md does not resolve (the manifest is the
        // marker, ADR-0017 §5): the dir exists but the probe is for its SKILL.md.
        let fs = MockFs::new();
        fs.touch("/root1/review"); // dir present, but no SKILL.md
        let resolved = prep(&["/root1"]).resolve(&["review".into()], &fs);
        assert!(resolved.is_empty());
    }

    #[test]
    fn resolve_unresolved_name_is_silently_dropped() {
        // A name that resolves nowhere is dropped, never fatal; the resolved ones
        // around it still come through in order.
        let fs = MockFs::new();
        plant(&fs, "/root1", "present");
        let resolved =
            prep(&["/root1"]).resolve(&["missing".into(), "present".into(), "gone".into()], &fs);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "present");
    }

    #[test]
    fn prepare_stages_flat_under_scratch_and_grants_read_only() {
        // The end-to-end chokepoint step (Revision §1/§2/§3): a resolved namespaced
        // skill is staged FLAT into <scratch>/<subdir>/skills/<flat> — never under a
        // working dir or `.claude/` — and the resolved dir is granted BOTH reachable
        // and read-only (ADR-0017 §6). The staged plugin dir is returned.
        let fs = MockFs::new();
        plant(&fs, "/root1", "code/review");
        let grants = prepare_skills(
            &prep(&["/root1"]),
            "w",
            &["code/review".into()],
            &ctx(),
            &fs,
        );
        // Staged FLAT under scratch: the namespaced `code/review` became the single
        // flat segment `code-review` as a direct child of the plugin's `skills/`.
        assert!(fs.exists(Path::new("/scratch/run1/stage-here/skills/code-review")));
        // The link records source → flat scratch dest (under scratch, not working dir).
        assert_eq!(
            fs.linked(),
            vec![(
                PathBuf::from("/root1/code/review"),
                PathBuf::from("/scratch/run1/stage-here/skills/code-review"),
            )]
        );
        // The resolved dir (NOT the staged link) is granted reachable and read-only.
        assert_eq!(grants.reachable, vec![PathBuf::from("/root1/code/review")]);
        assert_eq!(grants.read_only, vec![PathBuf::from("/root1/code/review")]);
        // The staged plugin dir under scratch is handed back for the provider.
        assert_eq!(
            grants.staging_dir,
            Some(PathBuf::from("/scratch/run1/stage-here"))
        );
    }

    #[test]
    fn prepare_is_a_no_op_for_a_kind_with_no_staging_subdir() {
        // A worker kind absent from the map declares no skills concept: even a
        // resolvable skill produces no links, no grants, and no staging dir.
        let fs = MockFs::new();
        plant(&fs, "/root1", "review");
        let grants = prepare_skills(
            &prep(&["/root1"]),
            "other-kind", // not in the staging map
            &["review".into()],
            &ctx(),
            &fs,
        );
        assert_eq!(grants, SkillGrants::default());
        assert!(grants.staging_dir.is_none());
        assert!(fs.linked().is_empty());
    }

    #[test]
    fn prepare_with_no_resolved_skill_yields_no_staging_dir() {
        // A kind WITH a staging subdir but whose only name resolves nowhere stages
        // nothing: no grants and, crucially, no staging dir to hand the provider.
        let fs = MockFs::new();
        let grants = prepare_skills(&prep(&["/root1"]), "w", &["missing".into()], &ctx(), &fs);
        assert_eq!(grants, SkillGrants::default());
        assert!(grants.staging_dir.is_none());
    }

    #[test]
    fn prepare_never_overwrites_an_already_staged_skill() {
        // link_skill never overwrites an existing leaf, so a skill already staged
        // under that flat name is left untouched; the resolved dir is still granted.
        let fs = MockFs::new();
        plant(&fs, "/root1", "review");
        // Something already at the flat staged dest.
        fs.touch("/scratch/run1/stage-here/skills/review");
        let grants = prepare_skills(&prep(&["/root1"]), "w", &["review".into()], &ctx(), &fs);
        assert!(fs.exists(Path::new("/scratch/run1/stage-here/skills/review")));
        assert_eq!(grants.reachable, vec![PathBuf::from("/root1/review")]);
    }

    #[test]
    fn prepare_is_non_fatal_when_a_link_fails() {
        // A link that cannot be made is logged and skipped, never fatal: the grant is
        // still returned so the agent can reach the resolved dir, and the staging dir
        // is still handed back (the plugin area exists even if one link failed).
        let fs = MockFs::new().failing_links();
        plant(&fs, "/root1", "review");
        let grants = prepare_skills(&prep(&["/root1"]), "w", &["review".into()], &ctx(), &fs);
        assert_eq!(grants.reachable, vec![PathBuf::from("/root1/review")]);
        assert_eq!(grants.read_only, vec![PathBuf::from("/root1/review")]);
        assert_eq!(
            grants.staging_dir,
            Some(PathBuf::from("/scratch/run1/stage-here"))
        );
    }

    #[test]
    fn prepare_skips_a_later_flatten_collision_but_still_grants_it() {
        // The flatten is non-injective (Revision §3): `a/b` and `a\b` both flatten to
        // the staged segment `a-b`. The FIRST listed name claims the segment and is
        // staged; the later colliding name is SKIPPED (no second link) but STILL granted
        // reachable read-only — so a collision is loud (warned), never a silent drop.
        let fs = MockFs::new();
        plant(&fs, "/root1", "a/b");
        plant(&fs, "/root1", "a\\b");
        let grants = prepare_skills(
            &prep(&["/root1"]),
            "w",
            &["a/b".into(), "a\\b".into()],
            &ctx(),
            &fs,
        );
        // Exactly ONE link was attempted — the first name to claim `a-b`. The later
        // colliding name produced no link (it was skipped, not silently overwritten).
        assert_eq!(
            fs.linked(),
            vec![(
                PathBuf::from("/root1/a/b"),
                PathBuf::from("/scratch/run1/stage-here/skills/a-b"),
            )]
        );
        // Both resolved dirs are STILL granted reachable and read-only — grants do not
        // collide, only the single staged plugin symlink does.
        assert_eq!(
            grants.reachable,
            vec![PathBuf::from("/root1/a/b"), PathBuf::from("/root1/a\\b")]
        );
        assert_eq!(
            grants.read_only,
            vec![PathBuf::from("/root1/a/b"), PathBuf::from("/root1/a\\b")]
        );
        // The plugin dir is still handed back (something staged).
        assert_eq!(
            grants.staging_dir,
            Some(PathBuf::from("/scratch/run1/stage-here"))
        );
    }

    #[test]
    fn prepare_does_not_flag_a_repeated_identical_name_as_a_collision() {
        // The SAME name listed twice is not a flatten collision (only DISTINCT names
        // sharing a segment are): the second occurrence re-links the same segment and
        // the never-overwrite rule leaves the first staged — no warning, no skip.
        let fs = MockFs::new();
        plant(&fs, "/root1", "review");
        let grants = prepare_skills(
            &prep(&["/root1"]),
            "w",
            &["review".into(), "review".into()],
            &ctx(),
            &fs,
        );
        // Both occurrences attempt the same link (the second is a no-op overwrite, not
        // a collision skip), and both are granted.
        assert_eq!(
            fs.linked(),
            vec![
                (
                    PathBuf::from("/root1/review"),
                    PathBuf::from("/scratch/run1/stage-here/skills/review"),
                ),
                (
                    PathBuf::from("/root1/review"),
                    PathBuf::from("/scratch/run1/stage-here/skills/review"),
                ),
            ]
        );
        assert_eq!(grants.reachable.len(), 2);
    }

    #[test]
    fn staging_subdir_lookup_reflects_the_map() {
        let p = prep(&["/root1"]);
        assert_eq!(p.staging_subdir("w"), Some(Path::new("stage-here")));
        assert_eq!(p.staging_subdir("unknown"), None);
    }

    /// Plant a `SKILL.md` with the given frontmatter body under `<dir>`.
    fn plant_manifest(fs: &MockFs, dir: &str, frontmatter: &str) {
        fs.put(
            format!("{dir}/SKILL.md"),
            format!("---\n{frontmatter}\n---\n"),
        );
    }

    #[test]
    fn declared_executables_reads_the_inline_list() {
        // The pinned inline flow-list is parsed into trimmed program names, in order
        // (ADR-0044) — the git-using forge shape.
        let fs = MockFs::new();
        plant_manifest(&fs, "/skill", "requires-executables: [python3, git]");
        assert_eq!(
            declared_executables(Path::new("/skill"), &fs).expect("parses"),
            vec!["python3".to_string(), "git".to_string()]
        );
    }

    #[test]
    fn declared_executables_absent_field_yields_empty() {
        // Silence by omission: a manifest without the field declares no executables.
        let fs = MockFs::new();
        plant_manifest(&fs, "/skill", "description: a skill with no host deps");
        assert!(declared_executables(Path::new("/skill"), &fs)
            .expect("parses")
            .is_empty());
    }

    #[test]
    fn declared_executables_empty_list_yields_empty() {
        // An explicit empty list is a valid empty declaration, not malformed.
        let fs = MockFs::new();
        plant_manifest(&fs, "/skill", "requires-executables: []");
        assert!(declared_executables(Path::new("/skill"), &fs)
            .expect("parses")
            .is_empty());
    }

    #[test]
    fn declared_executables_rejects_a_missing_bracket() {
        // Strict-prop: a present-but-unparseable value (no inline-list brackets) is a
        // malformed manifest, surfaced with the skill dir and a reason.
        let fs = MockFs::new();
        plant_manifest(&fs, "/skill", "requires-executables: python3");
        let err = declared_executables(Path::new("/skill"), &fs).expect_err("malformed");
        assert_eq!(err.dir(), Path::new("/skill"));
        assert!(err.problem().contains("inline list"), "{}", err.problem());
    }

    #[test]
    fn declared_executables_rejects_an_empty_token() {
        // An empty comma-token (a stray `,`) is malformed, distinct from an empty list.
        let fs = MockFs::new();
        plant_manifest(&fs, "/skill", "requires-executables: [python3, ]");
        let err = declared_executables(Path::new("/skill"), &fs).expect_err("malformed");
        assert!(
            err.problem().contains("empty program name"),
            "{}",
            err.problem()
        );
    }

    #[test]
    fn diagnostics_route_through_the_context_sink_not_raw_stderr() {
        // ADR-0027 CRITICAL invariant: the per-fire skill-prepare diagnostics (here a
        // flatten collision) must route through the run context's LogSink — so in
        // interactive mode they land in the service's scrollback, never the alternate
        // screen — not a raw `eprintln!`. A capturing sink on the context proves it.
        use crate::log::{LogSink, LogStream};
        use std::sync::{Arc, Mutex};

        let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        struct Capture(Arc<Mutex<Vec<String>>>);
        impl LogSink for Capture {
            fn write_line(&self, _stream: LogStream, line: &[u8]) {
                self.0
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(line).into_owned());
            }
        }
        let fs = MockFs::new();
        plant(&fs, "/root1", "a/b");
        plant(&fs, "/root1", "a\\b"); // both flatten to `a-b` → a collision warning
        let ctx = ctx().with_log(Arc::new(Capture(Arc::clone(&captured))));
        let _ = prepare_skills(
            &prep(&["/root1"]),
            "w",
            &["a/b".into(), "a\\b".into()],
            &ctx,
            &fs,
        );
        let seen = captured.lock().unwrap();
        assert_eq!(seen.len(), 1, "exactly one collision diagnostic captured");
        assert!(
            seen[0].contains("flattens to the same staged name"),
            "{:?}",
            seen[0]
        );
        // The diagnostic prose uses a plain hyphen, not an em dash (UI-string sweep).
        assert!(
            !seen[0].contains('—'),
            "no em dash in the collision diagnostic: {:?}",
            seen[0]
        );
        assert!(seen[0].ends_with('\n'), "{:?}", seen[0]);
    }
}
