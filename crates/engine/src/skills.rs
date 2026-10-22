//! The pure skill-preparation step (ADR-0017 §5/§6, ADR-0062 amendment
//! 2026-07-12): resolve named skills to a source and **stage** each as a flat
//! entry, by **copy**, under the run's scratch plugin area.
//!
//! Vendor-blind and OS-free: resolution walks the physical search roots through the
//! [`FileSystem`] seam (never `std::fs`), then consults the compiled-in bundled
//! skills through the injected [`BundledSkills`] seam (the engine names no
//! `include_dir!`). The one vendor-specific input — the relative subdir, **beneath
//! the run's scratch**, a worker stages its skills into — arrives as an **opaque
//! relative path** assembled by the wiring ([`SkillPrep`]). This module names no
//! `.claude` literal, no `plugin.json`, no `--plugin-dir`, and no OS API; it is
//! unit-tested against a fake [`FileSystem`] and a fake [`BundledSkills`].
//!
//! **Bundled skills are a virtual lowest-precedence root (ADR-0062 amendment).** The
//! embed is consulted *after* every physical root misses, so an override in a
//! physical root always shadows a bundled skill; only the resolved skill is
//! materialized (no per-run extract-all). This replaces the retired persistent
//! `skills_system` reconcile tier — the embed now reaches resolution directly. (That
//! tier exists in no layout any more, so it is named without a path.)
//!
//! **Where skills land (ADR-0019 §2/§5).** afkd never writes into the project's
//! tracked tree or a `.claude/` directory. The staged skills live under the run's
//! `.afkd/` **scratch** area, as a plugin the vendor CLI is pointed at. The engine
//! **copies** the resolved dirs flat under `<scratch>/<staging-subdir>/skills/`; the
//! provider owns the plugin manifest + the launch flag (it knows the staged path as
//! a vendor-blind value on the [`WorkerTask`](crate::worker::WorkerTask)).
//!
//! **Copy, not symlink; no separate grant (ADR-0062 amendment).** Staging copies the
//! resolved dir (mode bits preserved, so executable helpers keep their exec bit)
//! rather than symlinking it. Because the copy physically lives inside the run's
//! scratch — which the interpreter already grants read-write — the agent reaches and
//! runs it with **no** extra reachable/read-only grant. Skills are therefore
//! writable-but-throwaway per run: a mutation dies with the run and cannot poison the
//! source (the source is no longer reachable at all). This is a deliberate departure
//! from ADR-0017 §6's outside-tree read-only carve-out.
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
//! tree), which is silent.
//!
//! The shape mirrors the established ownership: `skills` is a typed core
//! [`Agent`](afkd_lang::Agent) fact (like `timeout`), the resolution is pure
//! logic the engine owns, and the staged plugin dir flows to the provider on the
//! unchanged [`WorkerTask`](crate::worker::WorkerTask).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::context::RunContext;
use crate::filesystem::FileSystem;

/// A provider of skills **compiled into the binary** (ADR-0020 §4, ADR-0062
/// amendment), injected into [`SkillPrep`] the same way [`FileSystem`] is: the engine
/// names no `include_dir!`, only this trait, so it stays vendor-blind and OS-free.
///
/// The embed acts as the **lowest-precedence virtual search root** — consulted only
/// after every physical root misses (an override always shadows a bundled skill).
/// A bundled skill is materialized into the run's scratch **only when it actually
/// resolves** ([`extract`](BundledSkills::extract)); its manifest is read without
/// touching disk ([`manifest`](BundledSkills::manifest)) so the `validate`/`doctor`
/// host-requirement pass stays hermetic.
pub trait BundledSkills: std::fmt::Debug + Send + Sync {
    /// Whether the embed carries a skill named `name` (a cheap membership probe used
    /// in resolution — hot in `doctor`, which resolves every agent's skills).
    fn contains(&self, name: &str) -> bool;
    /// The bundled skill's `SKILL.md` text, or `None` when the embed carries no such
    /// skill (or it has no manifest). Read from the compiled-in bytes, never disk,
    /// so a build-time probe stays hermetic.
    fn manifest(&self, name: &str) -> Option<String>;
    /// Materialize the bundled skill `name` as a flat unit under `dst`,
    /// mode-preserving (executable helpers keep their bit) and **never overwriting**
    /// an existing `dst` — mirroring [`FileSystem::link_skill`]'s copy contract for a
    /// physical root.
    fn extract(&self, name: &str, dst: &Path) -> std::io::Result<()>;
}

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
/// (Revision §3): each path separator becomes `-` and the scope sigil `@` is dropped,
/// so `code/review` stages as `code-review`, `@scope/plug/review` as
/// `scope-plug-review`, and `review` stages unchanged. Kebab-case (`-`) is the only
/// legal Claude Code plugin/skill name separator (ADR-0021). The config-facing spelling
/// is untouched; this is an internal transform so a namespaced name becomes one flat
/// plugin skill (a `--plugin-dir` plugin cannot nest skills).
///
/// **Why `@` is stripped rather than left alone.** A plugin-supplied skill is named
/// `<plugin>/<skill>`, and a scoped plugin's name carries the `@` of its scope — so the
/// name afkd *itself* composes can hold a character ADR-0021 refuses, and the staged
/// skill would simply not load. `@` is the one character afkd introduces into a skill
/// name, which is why sanitizing it does not reopen ADR-0021's "further legality is the
/// author's problem" stance: an author's own segment is still passed through verbatim.
/// It is **removed**, not mapped to `-`, because a leading hyphen is as illegal as a
/// leading `@`.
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
/// Dropping `@` widens that non-injectivity by one more case (`@a/b` and `a/b` both give
/// `a-b`), which the same within-set check already catches.
fn flatten_name(name: &str) -> String {
    name.replace(['/', '\\'], "-").replace('@', "")
}

/// The part of skill `name` that addresses a skill **inside** the plugin called `plugin`,
/// or `None` when the name does not address that plugin at all (ADR-0082 amendment).
///
/// The match is on whole path segments with a non-empty remainder, so `inbox` matches
/// `inbox/triage` (remainder `triage`) but neither `inbox` alone — a plugin's skills
/// directory is not itself a skill — nor `inboxer/triage`, whose `inbox` is a string
/// prefix and not a segment one.
fn skill_under(plugin: &str, name: &str) -> Option<String> {
    let rest = name.strip_prefix(plugin)?.strip_prefix('/')?;
    match rest.is_empty() || rest.starts_with('/') {
        true => None,
        false => Some(rest.to_string()),
    }
}

/// The skill-preparation configuration injected into the interpreter (ADR-0017
/// §4/§8, Revision §2), assembled by the wiring the same way the interpreter
/// receives its `FileSystem`, workflows, and agents.
///
/// It carries the inputs the engine cannot name itself: the ordered search
/// **roots** under which a skill name resolves (call-site constants the wiring
/// spells, ADR-0017 §5 — the engine is spelling-independent), the skills directory
/// each **installed plugin** supplies under its own name (ADR-0082 amendment — again
/// pairs the wiring spells, so the engine names no plugins root), and the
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
    /// The ordered **physical** roots a skill name is resolved under (ADR-0017 §5):
    /// the project-local `.afkd/skills` then the user-home `.afkd/skills` — first hit
    /// wins. Spelled by the wiring as call-site constants; this module only walks them
    /// in order. The compiled-in bundled skills ([`bundled`](Self::bundled)) are a
    /// **virtual** root consulted after these all miss (ADR-0062 amendment).
    roots: Vec<PathBuf>,
    /// Each **installed plugin**'s name paired with the `skills` directory it supplies
    /// (ADR-0082 amendment), searched after every physical root and before the embed. A
    /// name resolves against one of these only when the plugin's name is a path-segment
    /// prefix of it — `inbox/triage` under the `inbox` plugin — so an operator's own
    /// root always shadows a plugin's copy and a plugin can never shadow a bundled name.
    /// Handed over by the wiring exactly as [`roots`](Self::roots) is: the engine learns
    /// no plugins root and no environment variable, only that a prefix maps to a
    /// directory.
    plugin_roots: Vec<(String, PathBuf)>,
    /// Each worker kind's staging subdir (Revision §2): the opaque relative path,
    /// beneath the run's **scratch**, a worker of that kind stages skills into. A
    /// kind absent here has no skills concept (staging is a no-op).
    staging_subdirs: HashMap<String, PathBuf>,
    /// The compiled-in bundled skills, injected by the wiring (which owns
    /// `include_dir!`) as the **lowest-precedence virtual root** (ADR-0062
    /// amendment): consulted only after every physical root misses, so an override
    /// always shadows a bundled skill. `None` when no embed is attached (skill prep
    /// then resolves against the physical roots alone — the engine's own test seams).
    bundled: Option<Arc<dyn BundledSkills>>,
}

impl SkillPrep {
    /// Build a skill-prep config from the ordered search `roots` and the
    /// `kind → staging-subdir` map (Revision §2, ADR-0017 §4/§5/§8). No bundled-skill
    /// embed is attached; use [`with_bundled`](Self::with_bundled) to add one.
    pub fn new(roots: Vec<PathBuf>, staging_subdirs: HashMap<String, PathBuf>) -> Self {
        Self {
            roots,
            plugin_roots: Vec::new(),
            staging_subdirs,
            bundled: None,
        }
    }

    /// Attach the compiled-in bundled skills as the lowest-precedence virtual root
    /// (ADR-0062 amendment), injected by the wiring the same way the [`FileSystem`]
    /// is. Additive builder so the existing [`new`](Self::new)/[`Default`] callers
    /// (the engine's own test seams) keep working with no embed.
    pub fn with_bundled(mut self, bundled: Arc<dyn BundledSkills>) -> Self {
        self.bundled = Some(bundled);
        self
    }

    /// Attach the installed plugins' skills directories as the tier between the physical
    /// roots and the embed (ADR-0082 amendment), each paired with the plugin's own name.
    /// Additive builder in the shape of [`with_bundled`](Self::with_bundled), so the
    /// existing [`new`](Self::new)/[`Default`] callers keep resolving against the
    /// physical roots and the embed alone.
    pub fn with_plugin_roots(mut self, plugin_roots: Vec<(String, PathBuf)>) -> Self {
        self.plugin_roots = plugin_roots;
        self
    }

    /// The staging subdir a worker of `kind` stages its skills into (beneath the
    /// run's scratch), or `None` when the kind declared none (skill staging is then
    /// a no-op for its agents).
    pub fn staging_subdir(&self, kind: &str) -> Option<&Path> {
        self.staging_subdirs.get(kind).map(PathBuf::as_path)
    }

    /// Resolve each name in `skills` to a source by searching the configured
    /// physical roots **in order** (first hit wins, ADR-0017 §5), then falling
    /// through to the bundled-skill embed (ADR-0062 amendment).
    ///
    /// A physical hit is a candidate directory under which `<dir>/SKILL.md` exists (probed
    /// through the [`FileSystem`] seam). A name is a **relative path**, single-segment
    /// (`review`), namespaced (`code/review`), or an installed plugin's name followed by
    /// the skill it supplies (`inbox/triage`). When no physical candidate holds the name,
    /// the embed is consulted, so a bundled skill
    /// resolves only if no override shadowed it. A name that resolves nowhere is
    /// **silently dropped** — never fatal. The result pairs each resolved name with
    /// its source, in the input order of the names that resolved.
    pub fn resolve(&self, skills: &[String], fs: &dyn FileSystem) -> Vec<ResolvedSkill> {
        skills
            .iter()
            .filter_map(|name| self.resolve_one(name, fs))
            .collect()
    }

    /// Resolve one skill `name`: the physical candidates in order first (project → user
    /// → installed plugin, see [`candidate_dirs`](Self::candidate_dirs)), then the bundled
    /// embed; `None` if it resolves nowhere (silently dropped, never fatal). The
    /// embed is consulted last, so it is the lowest-precedence virtual root and an
    /// override always shadows a bundled skill (ADR-0062 amendment).
    fn resolve_one(&self, name: &str, fs: &dyn FileSystem) -> Option<ResolvedSkill> {
        for dir in self.candidate_dirs(name) {
            if fs.exists(&Self::manifest_in(&dir)) {
                return Some(ResolvedSkill {
                    name: name.to_string(),
                    source: SkillSource::Root(dir),
                });
            }
        }
        // Every physical root missed: fall through to the compiled-in embed, if one is
        // attached. This is what makes bundled skills the lowest-precedence root.
        if self.is_bundled(name) {
            return Some(ResolvedSkill {
                name: name.to_string(),
                source: SkillSource::Bundled,
            });
        }
        None
    }

    /// The **physical** directories `name` would resolve to, in precedence order
    /// (project → user → installed plugin) — `<root>/<name>` under each configured root,
    /// the name joined as the relative path it is, then the one plugin root that supplies
    /// it. Pure: no [`FileSystem`], no I/O; a caller stats them itself (the `doctor` skill
    /// probe) or through the seam ([`Self::resolve`]).
    ///
    /// A plugin candidate is offered only when the plugin's name is a **path-segment**
    /// prefix of `name` with a non-empty remainder: for `(inbox, <dir>)` and
    /// `inbox/triage` the candidate is `<dir>/triage`, while `inbox` alone (the plugin's
    /// skills directory is not itself a skill) and `inboxer/triage` (a string prefix that
    /// is not a segment one) offer nothing. So a name with no plugin prefix probes exactly
    /// the roots it probed before plugins existed — no extra candidates and no extra
    /// statting. At most **one** plugin can match, because a flat plugin name holds no `/`
    /// and a top-level `@` directory is a scope rather than a plugin, so ordering among
    /// the plugin roots is not load-bearing.
    ///
    /// Exposed so the readiness probe and resolution cannot drift: `resolve_one` is
    /// built on this, so the paths `doctor` reports as "looked in" are exactly the
    /// paths the run searches.
    pub fn candidate_dirs(&self, name: &str) -> Vec<PathBuf> {
        let rel = Path::new(name);
        let mut dirs: Vec<PathBuf> = self.roots.iter().map(|root| root.join(rel)).collect();
        dirs.extend(
            self.plugin_roots
                .iter()
                .filter_map(|(plugin, dir)| Some(dir.join(skill_under(plugin, name)?))),
        );
        dirs
    }

    /// The manifest path whose presence makes `dir` a resolvable skill —
    /// `<dir>/SKILL.md` (ADR-0017 §2/§5). The one place that marker is appended, so a
    /// caller outside the engine (the wiring's host-requirement declaration) never
    /// learns the skill layout.
    pub fn manifest_in(dir: &Path) -> PathBuf {
        dir.join(SKILL_MANIFEST)
    }

    /// Whether the attached embed carries `name` — the lowest-precedence virtual root's
    /// membership (ADR-0062 amendment), `false` when no embed is attached. A
    /// compiled-in static: knowing this touches no host, which is what lets the
    /// hermetic `validate` pass and the host-blind declaration both ask it.
    pub fn is_bundled(&self, name: &str) -> bool {
        self.bundled.as_ref().is_some_and(|b| b.contains(name))
    }

    /// The host executables a resolved skill declares in its `SKILL.md` frontmatter
    /// (ADR-0044), read through the source it resolved to (ADR-0062 amendment): a
    /// physical [`Root`](SkillSource::Root) reads its `dir/SKILL.md` through the
    /// [`FileSystem`] seam; a [`Bundled`](SkillSource::Bundled) skill parses the
    /// embed's manifest text (never touching disk, so a build-time probe stays
    /// hermetic). Both branch onto the same parse; errors carry the skill's identity
    /// (its `dir` for a root, its name for a bundled skill) so the caller can map it
    /// onto its own config error. See [`declared_executables`] for the parse contract.
    pub fn skill_executables(
        &self,
        resolved: &ResolvedSkill,
        fs: &dyn FileSystem,
    ) -> Result<Vec<String>, ManifestError> {
        match &resolved.source {
            SkillSource::Root(dir) => declared_executables(dir, fs),
            SkillSource::Bundled => {
                // Synthetic dir = the skill name, so a malformed bundled manifest still
                // names the offending skill in the error the app maps onto its config.
                let dir = PathBuf::from(&resolved.name);
                let text = self
                    .bundled
                    .as_ref()
                    .and_then(|b| b.manifest(&resolved.name))
                    .ok_or_else(|| ManifestError {
                        dir: dir.clone(),
                        problem: format!(
                            "could not read {SKILL_MANIFEST}: bundled skill '{}' has no manifest",
                            resolved.name
                        ),
                    })?;
                declared_executables_from_text(&dir, &text)
            }
        }
    }
}

/// Where a resolved skill's content comes from (ADR-0062 amendment): a physical
/// search [`Root`](SkillSource::Root) directory, or the compiled-in [`Bundled`](SkillSource::Bundled)
/// embed. Drives both staging ([`prepare_skills`]) and manifest reads
/// ([`SkillPrep::skill_executables`]) from the single resolve pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillSource {
    /// A physical root under a search path: the directory `<root>/<name>` the name
    /// resolved to, staged by copy (`link_skill`).
    Root(PathBuf),
    /// The compiled-in bundled-skill embed, staged by [`BundledSkills::extract`].
    Bundled,
}

/// One resolved skill: the name as written (a relative path) and the source it
/// resolved to, ready to be staged flat, by copy, under the scratch plugin area
/// (ADR-0017 §6, Revision §3, ADR-0062 amendment).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSkill {
    /// The skill name as written, a relative path (single-segment or namespaced).
    pub name: String,
    /// Where the name resolved — a physical root dir or the bundled embed.
    pub source: SkillSource,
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
pub(crate) fn declared_executables(
    dir: &Path,
    fs: &dyn FileSystem,
) -> Result<Vec<String>, ManifestError> {
    let manifest = dir.join(SKILL_MANIFEST);
    let text = fs.read(&manifest).map_err(|err| ManifestError {
        dir: dir.to_path_buf(),
        problem: format!("could not read {SKILL_MANIFEST}: {err}"),
    })?;
    declared_executables_from_text(dir, &text)
}

/// Parse the `requires-executables` declaration out of an already-read manifest
/// `text` (ADR-0044, ADR-0062 amendment), the shared core behind both
/// [`declared_executables`] (which reads `dir/SKILL.md` from disk) and
/// [`SkillPrep::skill_executables`]'s bundled branch (which parses the embed's
/// manifest text). `dir` names the skill only for the error path. Parse contract as
/// [`declared_executables`].
fn declared_executables_from_text(dir: &Path, text: &str) -> Result<Vec<String>, ManifestError> {
    // The value after `requires-executables:` in the frontmatter block, or `None`
    // when the field is absent (the common case — most skills declare nothing).
    let Some(value) = frontmatter_block(text).lines().find_map(|line| {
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

/// Prepare an agent's skills at the `run_agent` chokepoint (ADR-0017 §6, Revision
/// §1/§2/§3, ADR-0062 amendment): resolve each name, **copy** the resolved dir flat
/// under the run's scratch plugin area, and return the staged plugin dir for the
/// provider.
///
/// For each resolved skill of a worker whose `kind` declares a staging subdir:
/// 1. It is materialized as a **unit** into `<scratch>/<staging-subdir>/skills/<flat>`:
///    a physical root by `link_skill` copy, a bundled skill by the embed's `extract`
///    (ADR-0062 amendment). The flat name maps `/` → `-`, missing parents are created,
///    and neither path **overwrites** an existing leaf, so a skill already staged under
///    that flat name wins. The staging dir is under **scratch**, never under
///    `working_dir`, never `.claude/` (ADR-0019 §2/§5).
/// 2. A copy that cannot be made is **logged and skipped** — never fatal.
///
/// No separate grant is contributed (ADR-0062 amendment): the copy lives inside the
/// run's scratch, which the interpreter already grants read-write, so the agent
/// reaches and runs it with no reachable/read-only carve-out. Skills are thus
/// writable-but-throwaway per run — a departure from ADR-0017 §6's read-only stance.
///
/// **Flatten collisions are loud, not silent (Revision §3).** `flatten_name` is
/// non-injective, so two distinct resolved names can map to the same staged segment
/// within this one set (e.g. `a/b` and `a\b` → `a-b`). The **first** name to claim a
/// segment is staged; a later name claiming the **same** segment is **skipped with a
/// warning** that names both skills and the shared segment (a config smell). This is
/// distinct from step 1's benign never-overwrite (a skill already present in the
/// working tree), which stays silent.
///
/// When at least one skill resolved, the staged plugin dir
/// (`<scratch>/<staging-subdir>`) is returned for the provider to point the vendor
/// CLI at; `None` otherwise. A `kind` with no staging subdir (no skills concept) is a
/// **no-op**: `None`, nothing staged. Inside a worktree body the scratch is still the
/// run's scratch (outside the worktree copy), so the plugin stages there — never in
/// the copy's `.claude/`.
pub(crate) fn prepare_skills(
    prep: &SkillPrep,
    worker_kind: &str,
    skills: &[String],
    ctx: &RunContext,
    fs: &dyn FileSystem,
) -> Option<PathBuf> {
    let scratch_dir = ctx.scratch_dir.as_path();
    // Silence by omission: a worker that declared no staging subdir has no skills
    // concept, so there is nothing to stage.
    let subdir = prep.staging_subdir(worker_kind)?;
    // The plugin dir lives under the run's scratch (ADR-0019 §2/§5), and the staged
    // skills are flat direct children of its `skills/` dir (Revision §3).
    let plugin_dir = scratch_dir.join(subdir);
    let staged_skills_dir = plugin_dir.join(STAGED_SKILLS_DIR);
    // Which name first claimed each flat staged segment, so a later name that flattens
    // to the SAME segment is detected (the flatten is non-injective) and skipped loudly
    // rather than silently lost to the never-overwrite rule (Revision §3).
    let mut claimed: HashMap<String, String> = HashMap::new();
    let resolved = prep.resolve(skills, fs);
    for skill in &resolved {
        // Copy the whole resolved dir as a unit, FLAT, under the (flattened) name.
        // A namespaced `code/review` becomes one staged segment `code-review`
        // (Revision §3). A failure is logged and skipped — never fatal (ADR-0017 §6).
        let flat = flatten_name(&skill.name);
        // Detect a within-set flatten collision: a distinct earlier name already
        // staged this exact segment. Keep the first, skip-with-warning the later — a
        // config smell, distinct from the benign never-overwrite below.
        if let Some(first) = claimed.get(&flat) {
            if *first != skill.name {
                log_flatten_collision(ctx, first, &skill.name, &flat);
                continue;
            }
        } else {
            claimed.insert(flat.clone(), skill.name.clone());
        }
        let dst = staged_skills_dir.join(&flat);
        // Stage from the source the name resolved to (ADR-0062 amendment): a physical
        // root by copy (`link_skill`), the embed by extract — sharing the same
        // best-effort, never-overwrite, log-and-skip policy. The `None` arm is
        // unreachable by construction (a name only resolves `Bundled` when
        // `is_bundled` saw an attached embed); it keeps the match total without an
        // unwrap, and staging nothing is the inert reading if it ever were reached.
        let result = match &skill.source {
            SkillSource::Root(dir) => fs.link_skill(dir, &dst),
            SkillSource::Bundled => match &prep.bundled {
                Some(bundled) => bundled.extract(&skill.name, &dst),
                None => Ok(()),
            },
        };
        if let Err(err) = result {
            // Best-effort: a copy that cannot be made does not stop the run.
            log_link_failure(ctx, skill, &dst, &err);
        }
    }
    // Hand the provider the staged plugin dir only when at least one skill resolved,
    // so a run that resolves no skill leaves the provider with nothing to point at.
    (!resolved.is_empty()).then_some(plugin_dir)
}

/// Log a non-fatal skill-link failure (ADR-0017 §6). Factored out so the
/// best-effort policy is in one place; the engine performs no other I/O here.
///
/// Routed through the run's [`LogSink`](crate::log::LogSink) on `ctx` (ADR-0027), not a
/// raw `eprintln!`: this runs on the per-run skill-prepare path, which in interactive
/// mode runs inside `ratatui`'s alternate screen — a raw stderr write would corrupt the
/// frame. The default console sink assembles the same line the old `eprintln!` wrote and
/// renders it as printable cells; an interactive sink captures it into the service's
/// scrollback.
fn log_link_failure(ctx: &RunContext, resolved: &ResolvedSkill, dst: &Path, err: &std::io::Error) {
    let source = match &resolved.source {
        SkillSource::Root(dir) => dir.display().to_string(),
        SkillSource::Bundled => "the bundled skills".to_string(),
    };
    ctx.log_diagnostic(&format!(
        "skill '{}' from {source} could not be staged into {}: {err} (skipped)",
        resolved.name,
        dst.display(),
    ));
}

/// Log a within-set flatten collision (Revision §3): two distinct skill names flatten
/// to the same staged segment. Named loudly (both names + the shared segment) because
/// it is a config smell — distinct from the silent benign never-overwrite. The `kept`
/// name was staged; the `dropped` name is skipped.
///
/// Routed through the run's [`LogSink`](crate::log::LogSink) on `ctx` (ADR-0027), not a
/// raw `eprintln!`, for the same alternate-screen reason as [`log_link_failure`].
fn log_flatten_collision(ctx: &RunContext, kept: &str, dropped: &str, segment: &str) {
    ctx.log_diagnostic(&format!(
        "skill '{dropped}' flattens to the same staged name '{segment}' as skill '{kept}' \
         (already staged): '{dropped}' is not staged as a plugin skill - rename one to \
         avoid the collision (skipped)",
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

    /// A fake [`BundledSkills`] embed: it "carries" one named skill, returns a canned
    /// manifest for it, and records every `extract(name, dst)` call so a test can
    /// assert exactly what was materialized where (ADR-0062 amendment).
    #[derive(Debug, Default)]
    struct MockBundled {
        /// The one skill name this embed carries.
        name: String,
        /// The manifest text `manifest` returns for that skill (its `SKILL.md`).
        manifest: String,
        /// The `(name, dst)` extract calls, in order.
        extracted: Mutex<Vec<(String, PathBuf)>>,
    }

    impl MockBundled {
        fn new(name: &str, manifest: &str) -> Arc<Self> {
            Arc::new(Self {
                name: name.to_string(),
                manifest: manifest.to_string(),
                extracted: Mutex::new(Vec::new()),
            })
        }

        fn extracted(&self) -> Vec<(String, PathBuf)> {
            self.extracted.lock().expect("lock").clone()
        }
    }

    impl BundledSkills for MockBundled {
        fn contains(&self, name: &str) -> bool {
            name == self.name
        }
        fn manifest(&self, name: &str) -> Option<String> {
            (name == self.name).then(|| self.manifest.clone())
        }
        fn extract(&self, name: &str, dst: &Path) -> std::io::Result<()> {
            self.extracted
                .lock()
                .expect("lock")
                .push((name.to_string(), dst.to_path_buf()));
            Ok(())
        }
    }

    use std::sync::Mutex;

    #[test]
    fn flatten_name_collapses_namespaces_to_one_segment() {
        // `/` → `-`; a single-segment name is unchanged; nested separators each map.
        assert_eq!(flatten_name("review"), "review");
        assert_eq!(flatten_name("code/review"), "code-review");
        assert_eq!(flatten_name("a/b/c"), "a-b-c");
        // A scoped plugin's skill (ADR-0082 amendment): the `@` afkd itself put into the
        // name is REMOVED, not mapped — a staged `@testplugs-webui-triage` would not load
        // under ADR-0021, and neither would a leading `-`.
        assert_eq!(
            flatten_name("@testplugs/webui/triage"),
            "testplugs-webui-triage"
        );
        assert_eq!(
            flatten_name("@examples/web_ui/board-tour"),
            "examples-web_ui-board-tour"
        );
        assert_eq!(flatten_name("@a/b"), "a-b");
        assert_eq!(flatten_name("@x"), "x");
        // And the widened non-injectivity the collision check catches: `@a/b` and `a/b`
        // now share a segment.
        assert_eq!(flatten_name("a/b"), flatten_name("@a/b"));
    }

    #[test]
    fn candidate_dirs_offers_a_plugin_root_only_to_a_name_that_addresses_it() {
        // The plugin tier (ADR-0082 amendment) is offered ONLY on a path-segment prefix
        // match with a non-empty remainder. Asserted as whole vectors, so an extra
        // candidate fails rather than passes: `resolve_one` stats exactly what this
        // returns, which is how "no extra statting for a prefix-less name" is observable.
        let physical = [
            PathBuf::from("/repo/.afkd/skills"),
            PathBuf::from("/home/u/.config/afkd/skills"),
        ];
        let prep =
            prep(&["/repo/.afkd/skills", "/home/u/.config/afkd/skills"]).with_plugin_roots(vec![
                ("inbox".to_string(), PathBuf::from("/plugins/inbox/skills")),
                (
                    "@testplugs/webui".to_string(),
                    PathBuf::from("/plugins/@testplugs/webui/skills"),
                ),
            ]);
        let physical_for =
            |name: &str| -> Vec<PathBuf> { physical.iter().map(|root| root.join(name)).collect() };

        // A name with no plugin prefix probes exactly the roots it probed before plugins
        // existed — neither plugin contributes.
        assert_eq!(prep.candidate_dirs("review"), physical_for("review"));
        assert_eq!(
            prep.candidate_dirs("code/review"),
            physical_for("code/review")
        );
        // The bare plugin name is not a skill: its `skills` directory is a directory of
        // skills, not one.
        assert_eq!(prep.candidate_dirs("inbox"), physical_for("inbox"));
        // A string prefix that is not a SEGMENT prefix contributes nothing either.
        assert_eq!(
            prep.candidate_dirs("inboxer/triage"),
            physical_for("inboxer/triage")
        );
        // The match: the physical roots first (so an operator override shadows it), then
        // the one plugin that supplies the name — and nothing from the other plugin.
        let mut want = physical_for("inbox/triage");
        want.push(PathBuf::from("/plugins/inbox/skills/triage"));
        assert_eq!(prep.candidate_dirs("inbox/triage"), want);
        // The scoped plugin, whose own name carries a `/`: the remainder is the leaf
        // alone, and a nested remainder joins as the relative path it is.
        let mut want = physical_for("@testplugs/webui/triage");
        want.push(PathBuf::from("/plugins/@testplugs/webui/skills/triage"));
        assert_eq!(prep.candidate_dirs("@testplugs/webui/triage"), want);
        // The scope alone, and the scoped plugin's name alone, are both prefix-less as
        // far as the tier is concerned.
        assert_eq!(
            prep.candidate_dirs("@testplugs/webui"),
            physical_for("@testplugs/webui")
        );
        assert_eq!(
            prep.candidate_dirs("@testplugs"),
            physical_for("@testplugs")
        );
        // With no physical roots at all the plugin tier still answers, and alone.
        let plugin_only = SkillPrep::default().with_plugin_roots(vec![(
            "inbox".to_string(),
            PathBuf::from("/plugins/inbox/skills"),
        )]);
        assert_eq!(
            plugin_only.candidate_dirs("inbox/triage"),
            vec![PathBuf::from("/plugins/inbox/skills/triage")]
        );
        assert!(plugin_only.candidate_dirs("review").is_empty());
        // No roots configured (no home anchor, no project root) ⇒ no candidates; the
        // embed is then the only tier. The `doctor` probe appends the marker through
        // `manifest_in`, so it never learns the layout.
        assert!(SkillPrep::default().candidate_dirs("kanban").is_empty());
        assert_eq!(
            SkillPrep::manifest_in(Path::new("/repo/.afkd/skills/kanban/commenting")),
            PathBuf::from("/repo/.afkd/skills/kanban/commenting/SKILL.md")
        );
    }

    /// One row per resolution: what is planted where, which skill the embed carries, the
    /// names asked for, and what they resolve to (`None` for the embed). The tier is
    /// project → user → plugin → embed (ADR-0082 amendment, ADR-0062 amendment): the
    /// first root holding a name wins, so an operator override shadows a plugin's or the
    /// embed's copy. A namespaced name joins under each root as the relative path it is;
    /// a directory without its `SKILL.md` marker does not resolve (ADR-0017 §5); a name
    /// that resolves nowhere is dropped, never fatal; and a leaf a plugin does not carry
    /// is not taken from the embed under a name the embed cannot hold.
    #[test]
    fn resolve_walks_project_user_plugin_then_embed() {
        const PROJECT: &str = "/repo/.afkd/skills";
        const USER: &str = "/user/skills";
        const PLUGIN: &str = "/plugins/inbox/skills";
        type Planted = &'static [(&'static str, &'static str)];
        type Resolved = &'static [(&'static str, Option<&'static str>)];
        let rows: &[(&str, Planted, &str, &[&str], Resolved)] = &[
            (
                "only the plugin has it",
                &[(PLUGIN, "triage")],
                "kanban",
                &["inbox/triage"],
                &[("inbox/triage", Some("/plugins/inbox/skills/triage"))],
            ),
            (
                "the user tier shadows the plugin",
                &[(PLUGIN, "triage"), (USER, "inbox/triage")],
                "kanban",
                &["inbox/triage"],
                &[("inbox/triage", Some("/user/skills/inbox/triage"))],
            ),
            (
                "the project tier shadows both",
                &[
                    (PLUGIN, "triage"),
                    (USER, "inbox/triage"),
                    (PROJECT, "inbox/triage"),
                ],
                "kanban",
                &["inbox/triage"],
                &[("inbox/triage", Some("/repo/.afkd/skills/inbox/triage"))],
            ),
            (
                "a leaf the plugin does not carry",
                &[(PLUGIN, "triage")],
                "triage",
                &["inbox/triag"],
                &[],
            ),
            (
                "the first root wins",
                &[(PROJECT, "review"), (USER, "review")],
                "kanban",
                &["review"],
                &[("review", Some("/repo/.afkd/skills/review"))],
            ),
            (
                "falls through to a later root",
                &[(USER, "review")],
                "kanban",
                &["review"],
                &[("review", Some("/user/skills/review"))],
            ),
            (
                "a namespaced name joins under the root",
                &[(PROJECT, "code/review")],
                "kanban",
                &["code/review"],
                &[("code/review", Some("/repo/.afkd/skills/code/review"))],
            ),
            (
                "an unresolved name is dropped",
                &[(PROJECT, "present")],
                "kanban",
                &["missing", "present", "gone"],
                &[("present", Some("/repo/.afkd/skills/present"))],
            ),
            (
                "the embed is the last tier",
                &[],
                "kanban",
                &["kanban"],
                &[("kanban", None)],
            ),
            (
                "a physical root shadows the embed",
                &[(USER, "kanban")],
                "kanban",
                &["kanban"],
                &[("kanban", Some("/user/skills/kanban"))],
            ),
        ];
        for (label, planted, embedded, names, expected) in rows {
            let fs = MockFs::new();
            for (root, name) in *planted {
                plant(&fs, root, name);
            }
            let prep = prep(&[PROJECT, USER])
                .with_plugin_roots(vec![("inbox".to_string(), PathBuf::from(PLUGIN))])
                .with_bundled(MockBundled::new(embedded, "---\n---\n"));
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            let expected: Vec<ResolvedSkill> = expected
                .iter()
                .map(|(name, dir)| ResolvedSkill {
                    name: name.to_string(),
                    source: dir.map_or(SkillSource::Bundled, |d| SkillSource::Root(d.into())),
                })
                .collect();
            assert_eq!(prep.resolve(&names, &fs), expected, "{label}");
        }

        // The directory is there, but the probe is for its `SKILL.md`.
        let fs = MockFs::new();
        fs.touch("/repo/.afkd/skills/review");
        assert!(prep(&[PROJECT]).resolve(&["review".into()], &fs).is_empty());
    }

    /// `skill_executables` reads the winning resolution's manifest: the embed's text for
    /// a `Bundled` hit (no disk), the OVERRIDE's `SKILL.md` from disk when a physical
    /// root shadows the embed (ADR-0044).
    #[test]
    fn skill_executables_reads_the_winning_manifest() {
        let bundled =
            || MockBundled::new("kanban", "---\nrequires-executables: [python3, git]\n---\n");
        let fs = MockFs::new();
        let prep_bundled = prep(&["/root1"]).with_bundled(bundled());
        let resolved = prep_bundled.resolve(&["kanban".into()], &fs);
        assert_eq!(resolved[0].source, SkillSource::Bundled);
        assert_eq!(
            prep_bundled
                .skill_executables(&resolved[0], &fs)
                .expect("parses"),
            ["python3", "git"]
        );

        fs.put(
            "/root1/kanban/SKILL.md",
            "---\nrequires-executables: [git]\n---\n",
        );
        let resolved = prep_bundled.resolve(&["kanban".into()], &fs);
        assert!(matches!(resolved[0].source, SkillSource::Root(_)));
        assert_eq!(
            prep_bundled
                .skill_executables(&resolved[0], &fs)
                .expect("parses"),
            ["git"],
            "the physical override's manifest is read, not the bundled one"
        );
    }

    /// One row per staging (Revision §1/§2/§3, ADR-0062 and ADR-0082 amendments): a
    /// resolved skill is staged FLAT into `<scratch>/<subdir>/skills/<flat>` (never under
    /// a working dir or `.claude/`), a physical one by `link_skill` copy and a bundled one
    /// by the embed's `extract`, and the staged plugin dir is handed back. A plugin's
    /// skill stages under its flattened segment with no `@` left in it; an override
    /// shadows the embed, which is then never touched. A kind with no staging subdir, or
    /// no resolved skill, stages nothing and hands back no dir. An already-staged leaf is
    /// never overwritten, and a copy that fails is logged and skipped, never fatal.
    #[test]
    fn prepare_stages_each_resolved_skill_flat_under_scratch() {
        const STAGED: &str = "/scratch/run1/stage-here";
        type Pairs = &'static [(&'static str, &'static str)];
        struct Row {
            label: &'static str,
            planted: Pairs,
            failing_links: bool,
            kind: &'static str,
            names: &'static [&'static str],
            staging: Option<&'static str>,
            linked: Pairs,
            extracted: Pairs,
        }
        let rows = [
            Row {
                label: "a namespaced skill stages flat",
                planted: &[("/root1", "code/review")],
                failing_links: false,
                kind: "w",
                names: &["code/review"],
                staging: Some(STAGED),
                linked: &[(
                    "/root1/code/review",
                    "/scratch/run1/stage-here/skills/code-review",
                )],
                extracted: &[],
            },
            Row {
                label: "plugin skills stage under their flattened segment",
                planted: &[
                    ("/plugins/inbox/skills", "triage"),
                    ("/plugins/@testplugs/webui/skills", "triage"),
                ],
                failing_links: false,
                kind: "w",
                names: &["inbox/triage", "@testplugs/webui/triage"],
                staging: Some(STAGED),
                linked: &[
                    (
                        "/plugins/inbox/skills/triage",
                        "/scratch/run1/stage-here/skills/inbox-triage",
                    ),
                    (
                        "/plugins/@testplugs/webui/skills/triage",
                        "/scratch/run1/stage-here/skills/testplugs-webui-triage",
                    ),
                ],
                extracted: &[],
            },
            Row {
                label: "a bundled skill is extracted",
                planted: &[],
                failing_links: false,
                kind: "w",
                names: &["kanban"],
                staging: Some(STAGED),
                linked: &[],
                extracted: &[("kanban", "/scratch/run1/stage-here/skills/kanban")],
            },
            Row {
                label: "an override wins and nothing is extracted",
                planted: &[("/root1", "kanban")],
                failing_links: false,
                kind: "w",
                names: &["kanban"],
                staging: Some(STAGED),
                linked: &[("/root1/kanban", "/scratch/run1/stage-here/skills/kanban")],
                extracted: &[],
            },
            Row {
                label: "a kind with no staging subdir",
                planted: &[("/root1", "review")],
                failing_links: false,
                kind: "other-kind",
                names: &["review"],
                staging: None,
                linked: &[],
                extracted: &[],
            },
            Row {
                label: "no resolved skill",
                planted: &[],
                failing_links: false,
                kind: "w",
                names: &["missing"],
                staging: None,
                linked: &[],
                extracted: &[],
            },
            Row {
                label: "a failing copy is not fatal",
                planted: &[("/root1", "review")],
                failing_links: true,
                kind: "w",
                names: &["review"],
                staging: Some(STAGED),
                linked: &[("/root1/review", "/scratch/run1/stage-here/skills/review")],
                extracted: &[],
            },
        ];
        let paths = |pairs: Pairs| -> Vec<(PathBuf, PathBuf)> {
            pairs
                .iter()
                .map(|(a, b)| (PathBuf::from(a), PathBuf::from(b)))
                .collect()
        };
        for row in rows {
            let fs = if row.failing_links {
                MockFs::new().failing_links()
            } else {
                MockFs::new()
            };
            for (root, name) in row.planted {
                plant(&fs, root, name);
            }
            let bundled = MockBundled::new("kanban", "---\n---\n");
            let prep = prep(&["/root1"])
                .with_plugin_roots(vec![
                    ("inbox".to_string(), PathBuf::from("/plugins/inbox/skills")),
                    (
                        "@testplugs/webui".to_string(),
                        PathBuf::from("/plugins/@testplugs/webui/skills"),
                    ),
                ])
                .with_bundled(Arc::clone(&bundled) as Arc<dyn BundledSkills>);
            let names: Vec<String> = row.names.iter().map(|n| n.to_string()).collect();
            let staging = prepare_skills(&prep, row.kind, &names, &ctx(), &fs);
            let extracted: Vec<(String, PathBuf)> = row
                .extracted
                .iter()
                .map(|(n, d)| (n.to_string(), PathBuf::from(d)))
                .collect();
            assert_eq!(
                (staging, fs.linked(), bundled.extracted()),
                (row.staging.map(PathBuf::from), paths(row.linked), extracted),
                "{}",
                row.label
            );
            for (_, dst) in paths(row.linked) {
                assert_eq!(fs.exists(&dst), !row.failing_links, "{}", row.label);
            }
        }

        // An already-staged leaf is left untouched; the staging dir is still returned.
        let fs = MockFs::new();
        plant(&fs, "/root1", "review");
        fs.put("/scratch/run1/stage-here/skills/review", "already staged");
        let staging = prepare_skills(&prep(&["/root1"]), "w", &["review".into()], &ctx(), &fs);
        assert_eq!(staging, Some(PathBuf::from(STAGED)));
        assert_eq!(
            fs.read(Path::new("/scratch/run1/stage-here/skills/review"))
                .unwrap(),
            "already staged"
        );
    }

    /// The flatten is non-injective (Revision §3): `a/b` and `a\b` both flatten to the
    /// staged segment `a-b`, and dropping `@` widens it by one case (`@a/b`). The FIRST
    /// listed name claims the segment and is staged; a later DISTINCT name colliding with
    /// it is SKIPPED with a warning (no second copy, no silent overwrite). The same name
    /// listed twice is not a collision: it re-copies the same segment.
    #[test]
    fn prepare_skips_a_later_flatten_collision() {
        let staged = |leaf: &str| PathBuf::from(format!("/scratch/run1/stage-here/skills/{leaf}"));
        type Row = (&'static [&'static str], Vec<(PathBuf, PathBuf)>);
        let rows: [Row; 3] = [
            (
                &["a/b", "a\\b"],
                vec![(PathBuf::from("/root1/a/b"), staged("a-b"))],
            ),
            (
                &["a/b", "@a/b"],
                vec![(PathBuf::from("/root1/a/b"), staged("a-b"))],
            ),
            (
                &["review", "review"],
                vec![
                    (PathBuf::from("/root1/review"), staged("review")),
                    (PathBuf::from("/root1/review"), staged("review")),
                ],
            ),
        ];
        for (names, expected) in rows {
            let fs = MockFs::new();
            for name in names {
                plant(&fs, "/root1", name);
            }
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            let staging = prepare_skills(&prep(&["/root1"]), "w", &names, &ctx(), &fs);
            assert_eq!(fs.linked(), expected, "{names:?}");
            assert_eq!(
                staging,
                Some(PathBuf::from("/scratch/run1/stage-here")),
                "{names:?}"
            );
        }
    }

    /// The pinned inline flow-list (ADR-0044) parses into trimmed program names, in
    /// order; an absent field (silence by omission) and an explicit empty list declare
    /// none. A present-but-unparseable value is a malformed manifest, surfaced with the
    /// skill dir and a reason: no inline-list brackets, or an empty comma-token (a stray
    /// `,`), which is distinct from an empty list.
    #[test]
    fn declared_executables_parses_the_inline_list_strictly() {
        let rows: &[(&str, Result<&[&str], &str>)] = &[
            (
                "requires-executables: [python3, git]",
                Ok(&["python3", "git"]),
            ),
            ("description: a skill with no host deps — 日本", Ok(&[])),
            ("requires-executables: []", Ok(&[])),
            ("requires-executables: python3", Err("inline list")),
            (
                "requires-executables: [python3, ]",
                Err("empty program name"),
            ),
        ];
        for (frontmatter, expected) in rows {
            let fs = MockFs::new();
            fs.put("/skill/SKILL.md", format!("---\n{frontmatter}\n---\n"));
            match (declared_executables(Path::new("/skill"), &fs), expected) {
                (Ok(programs), Ok(want)) => assert_eq!(programs, *want, "{frontmatter}"),
                (Err(err), Err(want)) => {
                    assert_eq!(err.dir(), Path::new("/skill"));
                    assert!(
                        err.problem().contains(want),
                        "{frontmatter}: {}",
                        err.problem()
                    );
                }
                (got, _) => panic!("{frontmatter}: {got:?}"),
            }
        }
    }

    #[test]
    fn diagnostics_route_through_the_context_sink_not_raw_stderr() {
        // ADR-0027 CRITICAL invariant: the per-run skill-prepare diagnostics (here a
        // flatten collision) must route through the run context's LogSink — so in
        // interactive mode they land in the service's scrollback, never the alternate
        // screen — not a raw `eprintln!`. A capturing sink on the context proves it.
        use crate::log::LogSink;
        use crate::testutil::RecordingSink;
        use std::sync::Arc;

        let captured = RecordingSink::shared();
        let fs = MockFs::new();
        plant(&fs, "/root1", "a/b");
        plant(&fs, "/root1", "a\\b"); // both flatten to `a-b` → a collision warning
        let mut ctx = ctx();
        ctx.log = Arc::clone(&captured) as Arc<dyn LogSink>;
        let _ = prepare_skills(
            &prep(&["/root1"]),
            "w",
            &["a/b".into(), "a\\b".into()],
            &ctx,
            &fs,
        );
        let seen = captured.texts();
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
