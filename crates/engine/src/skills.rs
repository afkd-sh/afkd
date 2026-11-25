//! The pure skill-preparation step: resolve named skills to a directory and stage each, by
//! copy, as a flat entry under the run's scratch plugin area.
//!
//! Resolution walks the physical roots through the [`FileSystem`] seam, then the one
//! installed plugin the name addresses, so an operator's own copy always shadows a plugin's.
//! The staged copy lives inside the run's scratch, which the agent already reaches
//! read-write, so it needs no extra grant and a mutation dies with the run.
//!
//! A `--plugin-dir` plugin discovers skills only as direct children of `skills/`, so a
//! namespaced name is flattened to one kebab-case segment. The flatten is non-injective:
//! within one agent's set the first colliding name is staged and the later one is skipped
//! with a loud warning, unlike the silent never-overwrite of a skill already present.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::context::RunContext;
use crate::filesystem::FileSystem;

/// The manifest file whose presence marks a directory as a resolvable skill.
const SKILL_MANIFEST: &str = "SKILL.md";

/// The `SKILL.md` frontmatter key a skill declares its host executables under, as an
/// inline flow-list: `requires-executables: [python3, git]`.
const REQUIRES_EXECUTABLES_KEY: &str = "requires-executables";

/// The flat directory, beneath a worker's staging subdir, that holds the staged skills.
const STAGED_SKILLS_DIR: &str = "skills";

/// Flattens a skill name to one staged segment: each path separator becomes `-` and the
/// scope sigil `@` is dropped, so `@scope/plug/review` stages as `scope-plug-review`.
///
/// `@` is the one character afkd itself introduces into a skill name (a scoped plugin's
/// skills), and Claude Code refuses it, so it is removed; mapping it to `-` would leave an
/// equally illegal leading hyphen. Do not make this injective to dodge collisions: the
/// loud collision warning in [`prepare_skills`] is the contract.
fn flatten_name(name: &str) -> String {
    name.replace(['/', '\\'], "-").replace('@', "")
}

/// The part of skill `name` inside the plugin called `plugin`, or `None`. The match is on
/// whole segments with a non-empty remainder, so `inbox/triage` matches `inbox` but
/// neither `inbox` alone nor `inboxer/triage` do.
fn skill_under(plugin: &str, name: &str) -> Option<String> {
    let rest = name.strip_prefix(plugin)?.strip_prefix('/')?;
    if rest.is_empty() || rest.starts_with('/') {
        None
    } else {
        Some(rest.to_owned())
    }
}

/// The skill-preparation configuration the wiring injects into the interpreter: the
/// ordered search roots, each installed plugin's skills directory, and each worker kind's
/// staging subdir beneath the run's scratch. A worker kind absent
/// from that map has no skills concept, so staging is a no-op for its agents.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkillPrep {
    /// The ordered physical roots a skill name is resolved under; first hit wins.
    roots: Vec<PathBuf>,
    /// Each installed plugin's name paired with its `skills` directory, searched after every
    /// physical root, so an operator's own root shadows a plugin's copy.
    plugin_roots: Vec<(String, PathBuf)>,
    /// Each worker kind's staging subdir, a relative path beneath the run's scratch.
    staging_subdirs: HashMap<String, PathBuf>,
}

impl SkillPrep {
    /// Builds a skill-prep config from the ordered search `roots` and the
    /// `kind → staging-subdir` map, with no installed plugin.
    #[must_use]
    pub fn new(roots: Vec<PathBuf>, staging_subdirs: HashMap<String, PathBuf>) -> Self {
        Self {
            roots,
            plugin_roots: Vec::new(),
            staging_subdirs,
        }
    }

    /// Attaches the installed plugins' skills directories, each paired with the plugin's name.
    #[must_use]
    pub fn with_plugin_roots(mut self, plugin_roots: Vec<(String, PathBuf)>) -> Self {
        self.plugin_roots = plugin_roots;
        self
    }

    /// The staging subdir a worker of `kind` stages its skills into, or `None`.
    pub fn staging_subdir(&self, kind: &str) -> Option<&Path> {
        self.staging_subdirs.get(kind).map(PathBuf::as_path)
    }

    /// Resolves each name in `skills` to a directory, in precedence order. A name that resolves
    /// nowhere is silently dropped, never fatal; the result keeps the input order.
    pub fn resolve(&self, skills: &[String], fs: &dyn FileSystem) -> Vec<ResolvedSkill> {
        skills
            .iter()
            .filter_map(|name| self.resolve_one(name, fs))
            .collect()
    }

    /// Resolves one skill `name` to the first candidate directory holding its manifest.
    fn resolve_one(&self, name: &str, fs: &dyn FileSystem) -> Option<ResolvedSkill> {
        self.candidate_dirs(name)
            .into_iter()
            .find(|dir| fs.exists(&Self::manifest_in(dir)))
            .map(|dir| ResolvedSkill {
                name: name.to_owned(),
                dir,
            })
    }

    /// The physical directories `name` would resolve to, in precedence order: `<root>/<name>`
    /// under each root, then the one plugin root whose name is a segment prefix of it. Pure;
    /// `resolve` is built on it, so the paths `doctor` reports as "looked in" are exactly the
    /// paths a run searches.
    #[must_use]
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

    /// The manifest path whose presence makes `dir` a resolvable skill, so a caller outside
    /// the engine never learns the skill layout.
    #[must_use]
    pub fn manifest_in(dir: &Path) -> PathBuf {
        dir.join(SKILL_MANIFEST)
    }
}

/// One resolved skill: the name as written and the directory it resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSkill {
    /// The skill name as written, a relative path.
    pub name: String,
    /// The directory holding the skill's `SKILL.md`, staged by copy.
    pub dir: PathBuf,
}

impl ResolvedSkill {
    /// The host executables this skill declares in its `SKILL.md` frontmatter.
    ///
    /// # Errors
    ///
    /// Returns a [`ManifestError`] when the skill's `SKILL.md` cannot be read, or when its
    /// `requires-executables` value is malformed.
    pub fn executables(&self, fs: &dyn FileSystem) -> Result<Vec<String>, ManifestError> {
        declared_executables(&self.dir, fs)
    }
}

/// The host executables a skill declares under [`REQUIRES_EXECUTABLES_KEY`], read
/// through the [`FileSystem`] seam. An absent field or `[]` declares none; a present but
/// malformed value is a [`ManifestError`].
pub(crate) fn declared_executables(
    dir: &Path,
    fs: &dyn FileSystem,
) -> Result<Vec<String>, ManifestError> {
    let manifest = dir.join(SKILL_MANIFEST);
    let text = fs.read(&manifest).map_err(|err| ManifestError {
        dir: dir.to_path_buf(),
        problem: format!("could not read {SKILL_MANIFEST}: {err}"),
    })?;
    // Absent is the common case: most skills declare nothing.
    let Some(value) = frontmatter_block(&text).and_then(|block| {
        block.lines().find_map(|line| {
            line.trim()
                .strip_prefix(REQUIRES_EXECUTABLES_KEY)?
                .strip_prefix(':')
                .map(str::trim)
        })
    }) else {
        return Ok(Vec::new());
    };
    parse_inline_list(dir, value)
}

/// Returns the frontmatter block of a skill manifest: the text between an opening line that
/// is exactly `---` and the next line that is exactly `---`, both fences left out. A manifest
/// that does not open with a `---` line, or never closes it, has none.
#[must_use]
pub fn frontmatter_block(text: &str) -> Option<&str> {
    let is_fence = |line: &str| {
        let line = line.strip_suffix('\n').unwrap_or(line);
        line.strip_suffix('\r').unwrap_or(line) == "---"
    };
    let mut lines = text.split_inclusive('\n');
    let opening = lines.next().filter(|line| is_fence(line))?;
    let start = opening.len();
    let mut end = start;
    for line in lines {
        if is_fence(line) {
            return Some(&text[start..end]);
        }
        end += line.len();
    }
    None
}

/// Parses a `requires-executables` value as the inline list `[a, b, c]`; a missing bracket
/// or an empty token is a [`ManifestError`].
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
        programs.push(program.to_owned());
    }
    Ok(programs)
}

/// A skill manifest that could not be read, or whose `requires-executables` value is
/// malformed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestError {
    dir: PathBuf,
    problem: String,
}

impl ManifestError {
    /// The skill directory whose manifest was malformed.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The one-line reason the manifest could not be read as declared data.
    #[must_use]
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

/// Prepares an agent's skills at the `run_agent` chokepoint: resolves each name and stages
/// it flat under `<scratch>/<staging-subdir>/skills/<flat>`, never overwriting an
/// existing leaf. A copy that cannot be made is logged and skipped, never fatal.
///
/// Returns the staged plugin dir for the provider when at least one skill resolved, and
/// `None` for a worker kind with no staging subdir. It is under the run's scratch even
/// inside a worktree body, never a `.claude/`.
pub(crate) fn prepare_skills(
    prep: &SkillPrep,
    worker_kind: &str,
    skills: &[String],
    ctx: &RunContext,
    fs: &dyn FileSystem,
) -> Option<PathBuf> {
    let scratch_dir = ctx.scratch_dir.as_path();
    let subdir = prep.staging_subdir(worker_kind)?;
    let plugin_dir = scratch_dir.join(subdir);
    let staged_skills_dir = plugin_dir.join(STAGED_SKILLS_DIR);
    // Which name first claimed each flat segment, so a later name that flattens to the
    // same one is skipped loudly rather than lost to the never-overwrite rule.
    let mut claimed: HashMap<String, String> = HashMap::new();
    let resolved = prep.resolve(skills, fs);
    for skill in &resolved {
        let flat = flatten_name(&skill.name);
        if let Some(first) = claimed.get(&flat) {
            if *first != skill.name {
                log_flatten_collision(ctx, first, &skill.name, &flat);
                continue;
            }
        } else {
            claimed.insert(flat.clone(), skill.name.clone());
        }
        let dst = staged_skills_dir.join(&flat);
        if let Err(err) = fs.link_skill(&skill.dir, &dst) {
            log_link_failure(ctx, skill, &dst, &err);
        }
    }
    // With no skill resolved the provider has nothing to point at.
    (!resolved.is_empty()).then_some(plugin_dir)
}

/// Logs a non-fatal skill-copy failure through the run's sink: a raw stderr write would
/// corrupt an interactive front-end's alternate screen.
fn log_link_failure(ctx: &RunContext, resolved: &ResolvedSkill, dst: &Path, err: &std::io::Error) {
    ctx.log_diagnostic(&format!(
        "skill '{}' from {} could not be staged into {}: {err} (skipped)",
        resolved.name,
        resolved.dir.display(),
        dst.display(),
    ));
}

/// Logs a within-set flatten collision, naming both skills and the shared segment; `kept`
/// was staged and `dropped` skipped.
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

    /// A skill-prep config with unicode roots and kinds comes back from its JSON as the
    /// same value. It has no `PartialEq`, so the two are compared as `serde_json` values.
    #[test]
    fn a_skill_prep_round_trips_through_serde_json() {
        let prep = SkillPrep::new(
            vec![
                PathBuf::from("/home/zoë/skills"),
                PathBuf::from("/opt/技能"),
            ],
            HashMap::from([
                ("claude".to_owned(), PathBuf::from(".claude-plugin/skills")),
                ("gemini".to_owned(), PathBuf::from("扩展/skills")),
            ]),
        )
        .with_plugin_roots(vec![(
            "@acme/inbox".to_owned(),
            PathBuf::from("/plugins/acmé/skills"),
        )]);
        let text = serde_json::to_string(&prep).unwrap();
        let back: SkillPrep = serde_json::from_str(&text).unwrap();
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&prep).unwrap()
        );
        assert_eq!(back.staging_subdir("gemini"), prep.staging_subdir("gemini"));
    }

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
        map.insert("w".to_owned(), PathBuf::from("stage-here"));
        SkillPrep::new(roots.iter().map(PathBuf::from).collect(), map)
    }

    /// Plants a resolvable skill (its `SKILL.md`) under `<root>/<name>` in the mock.
    fn plant(fs: &MockFs, root: &str, name: &str) {
        fs.touch(format!("{root}/{name}/SKILL.md"));
    }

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
                ("inbox".to_owned(), PathBuf::from("/plugins/inbox/skills")),
                (
                    "@testplugs/webui".to_owned(),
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
            "inbox".to_owned(),
            PathBuf::from("/plugins/inbox/skills"),
        )]);
        assert_eq!(
            plugin_only.candidate_dirs("inbox/triage"),
            vec![PathBuf::from("/plugins/inbox/skills/triage")]
        );
        assert_eq!(plugin_only.candidate_dirs("review"), [] as [PathBuf; 0]);
        // No roots configured (no home anchor, no project root) ⇒ no candidates, so the
        // name resolves nowhere. The `doctor` probe appends the marker through
        // `manifest_in`, so it never learns the layout.
        assert_eq!(
            SkillPrep::default().candidate_dirs("kanban"),
            [] as [PathBuf; 0]
        );
        assert_eq!(
            SkillPrep::manifest_in(Path::new("/repo/.afkd/skills/kanban/commenting")),
            PathBuf::from("/repo/.afkd/skills/kanban/commenting/SKILL.md")
        );
    }

    /// One row per resolution: what is planted where, the names asked for, and the
    /// directories they resolve to. The tier is project → user → plugin (ADR-0082
    /// amendment): the first root holding a name wins, so an operator override shadows a
    /// plugin's copy. A namespaced name joins under each root as the relative path it is;
    /// a directory without its `SKILL.md` marker does not resolve (ADR-0017 §5); a name
    /// that resolves nowhere is dropped, never fatal; and a bare leaf no plugin addresses
    /// resolves nowhere, even when a plugin carries it.
    #[test]
    fn resolve_walks_project_user_then_plugin() {
        const PROJECT: &str = "/repo/.afkd/skills";
        const USER: &str = "/user/skills";
        const PLUGIN: &str = "/plugins/inbox/skills";
        type Planted = &'static [(&'static str, &'static str)];
        type Resolved = &'static [(&'static str, &'static str)];
        let rows: &[(&str, Planted, &[&str], Resolved)] = &[
            (
                "only the plugin has it",
                &[(PLUGIN, "triage")],
                &["inbox/triage"],
                &[("inbox/triage", "/plugins/inbox/skills/triage")],
            ),
            (
                "the user tier shadows the plugin",
                &[(PLUGIN, "triage"), (USER, "inbox/triage")],
                &["inbox/triage"],
                &[("inbox/triage", "/user/skills/inbox/triage")],
            ),
            (
                "the project tier shadows both",
                &[
                    (PLUGIN, "triage"),
                    (USER, "inbox/triage"),
                    (PROJECT, "inbox/triage"),
                ],
                &["inbox/triage"],
                &[("inbox/triage", "/repo/.afkd/skills/inbox/triage")],
            ),
            (
                "a leaf the plugin does not carry",
                &[(PLUGIN, "triage")],
                &["inbox/triag"],
                &[],
            ),
            (
                "a plugin's leaf named bare",
                &[(PLUGIN, "triage")],
                &["triage"],
                &[],
            ),
            (
                "the first root wins",
                &[(PROJECT, "review"), (USER, "review")],
                &["review"],
                &[("review", "/repo/.afkd/skills/review")],
            ),
            (
                "falls through to a later root",
                &[(USER, "review")],
                &["review"],
                &[("review", "/user/skills/review")],
            ),
            (
                "a namespaced name joins under the root",
                &[(PROJECT, "code/review")],
                &["code/review"],
                &[("code/review", "/repo/.afkd/skills/code/review")],
            ),
            (
                "an unresolved name is dropped",
                &[(PROJECT, "present")],
                &["missing", "present", "gone"],
                &[("present", "/repo/.afkd/skills/present")],
            ),
        ];
        for (label, planted, names, expected) in rows {
            let fs = MockFs::new();
            for (root, name) in *planted {
                plant(&fs, root, name);
            }
            let prep = prep(&[PROJECT, USER])
                .with_plugin_roots(vec![("inbox".to_owned(), PathBuf::from(PLUGIN))]);
            let names: Vec<String> = names.iter().map(ToString::to_string).collect();
            let expected: Vec<ResolvedSkill> = expected
                .iter()
                .map(|(name, dir)| ResolvedSkill {
                    name: name.to_string(),
                    dir: PathBuf::from(dir),
                })
                .collect();
            assert_eq!(prep.resolve(&names, &fs), expected, "{label}");
        }

        // The directory is there, but the probe is for its `SKILL.md`.
        let fs = MockFs::new();
        fs.touch("/repo/.afkd/skills/review");
        assert_eq!(
            prep(&[PROJECT]).resolve(&["review".into()], &fs),
            [] as [ResolvedSkill; 0]
        );
    }

    /// `executables` reads the winning resolution's manifest: a plugin's `SKILL.md`, then
    /// the OVERRIDE's once a physical root shadows the plugin (ADR-0044).
    #[test]
    fn executables_reads_the_winning_manifest() {
        let fs = MockFs::new();
        fs.put(
            "/plugins/inbox/skills/triage/SKILL.md",
            "---\nrequires-executables: [python3, git]\n---\n",
        );
        let prep = prep(&["/root1"]).with_plugin_roots(vec![(
            "inbox".to_owned(),
            PathBuf::from("/plugins/inbox/skills"),
        )]);
        let resolved = prep.resolve(&["inbox/triage".into()], &fs);
        assert_eq!(
            resolved[0].dir,
            PathBuf::from("/plugins/inbox/skills/triage")
        );
        assert_eq!(
            resolved[0].executables(&fs).expect("parses"),
            ["python3", "git"]
        );

        fs.put(
            "/root1/inbox/triage/SKILL.md",
            "---\nrequires-executables: [git]\n---\n",
        );
        let resolved = prep.resolve(&["inbox/triage".into()], &fs);
        assert_eq!(resolved[0].dir, PathBuf::from("/root1/inbox/triage"));
        assert_eq!(
            resolved[0].executables(&fs).expect("parses"),
            ["git"],
            "the physical override's manifest is read, not the plugin's"
        );
    }

    /// One row per staging (Revision §1/§2/§3, ADR-0082 amendment): a resolved skill is
    /// staged FLAT into `<scratch>/<subdir>/skills/<flat>` (never under a working dir or
    /// `.claude/`) by `link_skill` copy, and the staged plugin dir is handed back. A
    /// plugin's skill stages under its flattened segment with no `@` left in it; an
    /// override shadows the plugin's copy, which is then never touched. A kind with no
    /// staging subdir, or no resolved skill, stages nothing and hands back no dir. An
    /// already-staged leaf is never overwritten, and a copy that fails is logged and skipped,
    /// never fatal.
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
            },
            Row {
                label: "an override wins over the plugin's copy",
                planted: &[
                    ("/root1", "inbox/triage"),
                    ("/plugins/inbox/skills", "triage"),
                ],
                failing_links: false,
                kind: "w",
                names: &["inbox/triage"],
                staging: Some(STAGED),
                linked: &[(
                    "/root1/inbox/triage",
                    "/scratch/run1/stage-here/skills/inbox-triage",
                )],
            },
            Row {
                label: "a kind with no staging subdir",
                planted: &[("/root1", "review")],
                failing_links: false,
                kind: "other-kind",
                names: &["review"],
                staging: None,
                linked: &[],
            },
            Row {
                label: "no resolved skill",
                planted: &[],
                failing_links: false,
                kind: "w",
                names: &["missing"],
                staging: None,
                linked: &[],
            },
            Row {
                label: "a failing copy is not fatal",
                planted: &[("/root1", "review")],
                failing_links: true,
                kind: "w",
                names: &["review"],
                staging: Some(STAGED),
                linked: &[("/root1/review", "/scratch/run1/stage-here/skills/review")],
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
            let prep = prep(&["/root1"]).with_plugin_roots(vec![
                ("inbox".to_owned(), PathBuf::from("/plugins/inbox/skills")),
                (
                    "@testplugs/webui".to_owned(),
                    PathBuf::from("/plugins/@testplugs/webui/skills"),
                ),
            ]);
            let names: Vec<String> = row.names.iter().map(ToString::to_string).collect();
            let staging = prepare_skills(&prep, row.kind, &names, &ctx(), &fs);
            assert_eq!(
                (staging, fs.linked()),
                (row.staging.map(PathBuf::from), paths(row.linked)),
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
        type Row = (&'static [&'static str], Vec<(PathBuf, PathBuf)>);
        let staged = |leaf: &str| PathBuf::from(format!("/scratch/run1/stage-here/skills/{leaf}"));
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
            let names: Vec<String> = names.iter().map(ToString::to_string).collect();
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

    /// Only a leading line that is exactly `---` opens the block, and only the next such
    /// line closes it: a `---` inside a value, a `----` rule, a leading blank line or a
    /// fence never closed give no early end and no block. CRLF fences count.
    #[test]
    fn frontmatter_block_takes_only_a_fenced_leading_block() {
        let rows: &[(&str, Option<&str>)] = &[
            ("---\nname: x\n---\nbody\n", Some("name: x\n")),
            (
                "---\ndescription: run it --- then stop\nrequires-executables: [git]\n---\n",
                Some("description: run it --- then stop\nrequires-executables: [git]\n"),
            ),
            ("# Title\nrequires-executables: [rm]\n---\n", None),
            ("\n---\na: 1\n---\n", None),
            ("----\na: 1\n----\n", None),
            ("--- \na: 1\n---\n", None),
            ("---\na: 1\nno close\n", None),
            ("---\r\na: 1\r\n---\r\nbody", Some("a: 1\r\n")),
            ("---\na: 1\n---", Some("a: 1\n")),
            ("---\n---\n", Some("")),
            ("---\na: --- b\n---x\n---\n", Some("a: --- b\n---x\n")),
            (
                "---\ndescription: 日本 — wide\n---\n",
                Some("description: 日本 — wide\n"),
            ),
            ("---", None),
            ("", None),
        ];
        for (text, want) in rows {
            assert_eq!(frontmatter_block(text), *want, "{text:?}");
        }
    }

    /// A manifest's `requires-executables` is read only between an opening line that is
    /// exactly `---` and the next such line: prose in a skill without frontmatter declares
    /// nothing and never fails the load, and a `---` inside a value does not end the block.
    #[test]
    fn declared_executables_reads_only_the_frontmatter_block() {
        let rows: &[(&str, &[&str])] = &[
            (
                "# Cleanup\n\nRemoves the build tree.\n\nrequires-executables: [rm]\n",
                &[],
            ),
            (
                "# Release helper\n\nThis skill shells out a lot.\n\
                 requires-executables: python3 and git, see below\n\n\
                 ## Usage\n\n---\n\nRun `release.py` from the repo root.\n",
                &[],
            ),
            (
                "---\nname: deploy\ndescription: run it --- then stop\n\
                 requires-executables: [git]\n---\n\n# Deploy\n\nPushes the tag.\n",
                &["git"],
            ),
            (
                "---\nname: tidy\ndescription: tidies — 日本\n---\n\n\
                 requires-executables: [rm]\n",
                &[],
            ),
            (
                "---\nname: open\nrequires-executables: [git]\n\nNo closing fence.\n",
                &[],
            ),
        ];
        for (text, want) in rows {
            let fs = MockFs::new();
            fs.put("/skill/SKILL.md", (*text).to_owned());
            match declared_executables(Path::new("/skill"), &fs) {
                Ok(programs) => assert_eq!(programs, *want, "{text}"),
                Err(err) => panic!("{text}: {err}"),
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
