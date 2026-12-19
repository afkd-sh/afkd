//! The installed-plugin tier: what is under `<config dir>/plugins`, read as data. One
//! directory per plugin, each with a [`MANIFEST_FILENAME`] declaring who it is, its shape and,
//! for a provider, its kinds, actions and withables, read by [`afkd_lang::manifest`]. A
//! provider's kinds register as `<install>.<kind>`. An unscoped plugin lives under `@local`;
//! a flat `plugins/inbox/` loads too, and a config names it `@local/inbox`. The manifest is
//! read, never run, so `validate` and `doctor` never spawn a stranger's binary; the one write is
//! [`crate::install`]'s rewrite of the `source` span in staging. [`Plugins::load_from`] is
//! pure over a path; [`PluginsRoot::installed`] resolves the real root, and the root of the
//! state directories every plugin's children are handed ([`ensure_state_dir`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;

use afkd_lang::{ConfigError, PluginShape};

/// The plugin protocol this build speaks, manifest v2: its own integer, not the control
/// wire's, since the two evolve for different reasons.
pub const PROTO_V2: u32 = 2;

/// Whether this build speaks plugin protocol `proto`.
pub(crate) fn speaks(proto: u32) -> bool {
    proto == PROTO_V2
}

/// The refusal of a manifest declaring a protocol this build does not speak.
fn unspoken(proto: u32) -> String {
    format!("declares plugin protocol {proto}; this afkd requires manifest v2 (proto = {PROTO_V2})")
}

/// The manifest every plugin's directory holds; a directory without one (an editor backup, a
/// stray checkout) is skipped in silence.
pub const MANIFEST_FILENAME: &str = "afkd-plugin.toml";

/// The directory inside a plugin holding the skills it supplies, `<plugin>/<skill>`.
const SKILLS_SUBDIR: &str = "skills";

/// The marker of a skill directory under [`SKILLS_SUBDIR`].
const SKILL_MANIFEST_FILENAME: &str = "SKILL.md";

/// The manifest as written. Unknown fields are tolerated, as on the wire: `proto` is the one
/// version gate, and refusing a field would mask a skew verdict.
#[derive(Debug, Deserialize)]
struct Manifest {
    name: String,
    version: String,
    proto: u32,
    shape: PluginShape,
    /// Where the plugin was fetched from, spanned: the install verbs rewrite exactly these
    /// bytes, so every comment and key order survives a write no TOML writer here could make.
    source: toml::Spanned<String>,
    /// The program the plugin is, relative to its directory. Shape-conditional, so
    /// [`Plugins::load_one`] states the rule: required for a provider or companion, refused
    /// for a conf pack.
    #[serde(default)]
    exec: Option<String>,
    /// Retired: afkd never builds a plugin. Read only to be noticed, at any value type, so a
    /// manifest an older afkd placed keeps loading while the install verbs refuse a new one.
    #[serde(default)]
    build: Option<serde::de::IgnoredAny>,
}

/// The one field of a manifest `update` still needs from one this afkd refuses.
#[derive(Debug, Deserialize)]
struct SourceOnly {
    source: String,
}

/// The `source` a manifest at `manifest_path` records, read for that line alone: every other
/// field may be one this afkd refuses. `None` for a file that cannot be read, is not TOML, or
/// records no `source` or a blank one.
pub(crate) fn recorded_source(manifest_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(manifest_path).ok()?;
    let SourceOnly { source } = toml::from_str(&text).ok()?;
    (!source.trim().is_empty()).then_some(source)
}

/// A provider's trigger or worker kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginKind {
    /// The plugin providing it, named in every message about it.
    pub(crate) plugin: String,
    /// The kind as its manifest names it, the leaf of `<install>.<kind>`.
    pub kind: String,
    /// The plugin protocol its manifest declares.
    pub(crate) proto: u32,
    /// The program spawned for this kind, `exec` joined onto the plugin's directory. Never run
    /// by discovery, and not canonicalized, so an unbuilt executable fails at use, visibly.
    pub(crate) exec: PathBuf,
    /// The `list`-typed settings, an array on the wire at any count.
    pub(crate) repeatable: Vec<String>,
    /// The typed schema of the providing plugin.
    pub(crate) schema: Arc<afkd_lang::PluginSchema>,
    /// The plugin's state directory, which its child is handed; `None` until a discovery that
    /// can name afkd's state directory stamps it ([`Plugins::with_state_root`]).
    pub(crate) state_dir: Option<PathBuf>,
}

/// A provider whose actions code may call or whose withables it may enter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActionProvider {
    /// The plugin as its manifest names it.
    pub(crate) plugin: String,
    /// Its install name, `@acme/kanban`, what code calls it by and its stderr's tag.
    pub(crate) install: String,
    /// The program to spawn, resolved against the plugin's directory.
    pub(crate) exec: PathBuf,
    /// The plugin protocol the call request carries.
    pub(crate) proto: u32,
    /// Its typed schema, which arguments bind against.
    pub(crate) schema: Arc<afkd_lang::PluginSchema>,
    /// The plugin's state directory, which every child for a call or a scope is handed.
    pub(crate) state_dir: Option<PathBuf>,
}

impl PluginKind {
    /// Trigger or, when `worker`, worker kind `kind` of plugin `name`, off its typed `schema`:
    /// a `list`-typed key is repeatable, optional or not, and a hook slot is code, not a key.
    fn of(
        name: &str,
        kind: &str,
        exec: &Path,
        decl: &afkd_lang::schema::KindSchema,
        schema: &Arc<afkd_lang::PluginSchema>,
        worker: bool,
    ) -> Self {
        use afkd_lang::ValueType;
        let checked = afkd_lang::schema::plugin_kind(decl, worker);
        Self {
            plugin: name.to_owned(),
            kind: kind.to_owned(),
            proto: PROTO_V2,
            exec: exec.to_path_buf(),
            repeatable: checked
                .settings
                .keys
                .iter()
                .filter(|key| match &key.ty {
                    ValueType::Optional(item, _) => matches!(**item, ValueType::List(_)),
                    ty => matches!(ty, ValueType::List(_)),
                })
                .map(|key| key.name.clone())
                .collect(),
            schema: Arc::clone(schema),
            state_dir: None,
        }
    }
}

/// One installed plugin as `afk plugins` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPlugin {
    /// The path it lives at under the plugins root.
    pub(crate) name: String,
    pub(crate) version: String,
    /// The plugin protocol its manifest declares.
    pub proto: u32,
    /// What it is: a provider, a companion or a conf pack.
    pub shape: PluginShape,
    /// Where it was installed from.
    pub(crate) source: String,
    /// What it provides, worded as a config writes it, in declaration order.
    pub(crate) kinds: Vec<String>,
    /// The leaf names of the skills it supplies, sorted. Every shape may supply them: a skill
    /// is data.
    pub(crate) skills: Vec<String>,
    /// The program a provider or companion is, never run by discovery; `None` iff a conf pack.
    pub exec: Option<PathBuf>,
    /// The plugin's directory, carried rather than re-derived: a companion's working
    /// directory, and not `exec`'s parent, since `exec` may be `bin/web`.
    pub dir: PathBuf,
    /// What a config's checker reads of it.
    pub schema: afkd_lang::PluginSchema,
    /// Whether its manifest still carries the retired `build`: an older afkd installed it as
    /// source, so `update` may look its name up once to reach the finished release.
    pub(crate) declares_build: bool,
    /// Its state directory, which a companion's `hello` hands over; `None` until stamped, as
    /// a kind's is.
    pub state_dir: Option<PathBuf>,
}

/// A plugin whose directory holds a manifest this afkd refuses: installed, but loaded as
/// nothing. `afk plugins` lists it and `afk update` restores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedPlugin {
    /// The path it lives at under the plugins root, as a loaded plugin's name is.
    pub(crate) name: String,
    /// The plugin's directory.
    pub(crate) dir: PathBuf,
    /// The `source` its manifest records, read leniently; `None` when that cannot be read.
    pub(crate) source: Option<String>,
}

/// Every plugin installed under one root, indexed by the kinds they provide. The empty value
/// is what `builtin()` carries, so it is never steered by a developer's disk.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Plugins {
    installed: Vec<InstalledPlugin>,
    /// The providers' trigger kinds, keyed `<install>.<kind>`.
    triggers: BTreeMap<String, PluginKind>,
    /// The providers' worker kinds, keyed `<install>.<kind>`.
    workers: BTreeMap<String, PluginKind>,
    /// The providers declaring actions or withables, by install name.
    actions: BTreeMap<String, ActionProvider>,
    /// The plugins at a usable name whose manifest was refused, in discovery order.
    refused: Vec<RefusedPlugin>,
}

impl Plugins {
    /// Walks `root` and loads every plugin, collecting every fault: a good plugin beside broken
    /// ones still loads. Pure over the path. An entry that is no directory or holds no manifest
    /// is skipped in silence. An `@`-named directory is a scope, walked one level deep, its
    /// names held to [`is_plugin_name`]; a plugin's name is the path it lives at, composed
    /// here since only the walk knows the scope. A manifest refused at a usable name is also
    /// recorded as a [`RefusedPlugin`], beside its fault.
    #[must_use]
    pub fn load_from(root: &Path) -> (Self, Vec<ConfigError>) {
        let mut plugins = Self::default();
        let mut faults: Vec<ConfigError> = Vec::new();

        for dir in sorted_dirs(root) {
            let leaf = file_name_of(&dir);
            if leaf.starts_with('@') {
                plugins.load_scope(&dir, &leaf, &mut faults);
                continue;
            }
            let manifest_path = dir.join(MANIFEST_FILENAME);
            if !manifest_path.is_file() {
                continue;
            }
            match plugins.load_one(&dir, &manifest_path, &leaf) {
                Ok(()) => {}
                Err(problem) => {
                    plugins.refuse(&dir, &manifest_path, leaf);
                    faults.push(ConfigError::PluginManifest {
                        path: manifest_path,
                        problem,
                    });
                }
            }
        }
        (plugins, faults)
    }

    /// Loads the plugins one level inside the scope `dir`, the scope's own fault first so faults
    /// stay in path order.
    fn load_scope(&mut self, dir: &Path, scope: &str, faults: &mut Vec<ConfigError>) {
        // A manifest directly in a scope is a plugin placed where a scope goes, never an
        // editor backup.
        let stray = dir.join(MANIFEST_FILENAME);
        if stray.is_file() {
            faults.push(ConfigError::PluginManifest {
                path: stray,
                problem: format!(
                    "sits directly inside `{scope}`; a directory whose name begins with \
                     `@` is a scope and holds plugins, not a manifest"
                ),
            });
        }

        for inner in sorted_dirs(dir) {
            let manifest_path = inner.join(MANIFEST_FILENAME);
            if !manifest_path.is_file() {
                continue;
            }
            let expected = format!("{scope}/{}", file_name_of(&inner));
            let usable = is_plugin_name(&expected);
            let loaded = if usable {
                self.load_one(&inner, &manifest_path, &expected)
            } else {
                Err(format!(
                    "lives at `{expected}` under the plugins root, which is not a usable \
                     plugin name: a scope is `@` followed by a name, and holds one level \
                     of directories that may not themselves begin with `@` or a dot"
                ))
            };
            if let Err(problem) = loaded {
                if usable {
                    self.refuse(&inner, &manifest_path, expected);
                }
                faults.push(ConfigError::PluginManifest {
                    path: manifest_path,
                    problem,
                });
            }
        }
    }

    /// Records the plugin `name` at `dir` whose manifest at `manifest_path` was refused.
    fn refuse(&mut self, dir: &Path, manifest_path: &Path, name: String) {
        self.refused.push(RefusedPlugin {
            name,
            dir: dir.to_path_buf(),
            source: recorded_source(manifest_path),
        });
    }

    /// Loads the one manifest at `manifest_path` under the `expected` name, or returns the
    /// problem refusing it. Kinds register as `<install>.<kind>`, so two plugins may share a
    /// leaf.
    fn load_one(&mut self, dir: &Path, manifest_path: &Path, expected: &str) -> Result<(), String> {
        let text = std::fs::read_to_string(manifest_path)
            .map_err(|err| format!("could not be read: {err}"))?;
        // `toml`'s and serde's complaints already carry the span or field, so they are only
        // folded to one line.
        let manifest: Manifest = toml::from_str(&text).map_err(|err| one_line(&err.to_string()))?;

        if !speaks(manifest.proto) {
            return Err(unspoken(manifest.proto));
        }
        // The name is the path the plugin lives at, which `uninstall` and `update` take; only
        // `@local` allows an unscoped name.
        if !same_plugin(expected, &manifest.name) {
            return Err(format!(
                "declares name `{}`, but it lives at `{expected}` under the plugins root",
                manifest.name
            ));
        }
        if manifest.name.trim().is_empty() {
            return Err("declares an empty `name`".to_owned());
        }
        // A conf pack's payload is config fragments, so an `exec` contradicts it; the other two
        // shapes are an executable.
        let exec = match (manifest.shape, manifest.exec.as_deref()) {
            (PluginShape::ConfPack, Some(_)) => {
                return Err(
                    "declares `exec`, but its shape is `conf-pack`; a conf pack ships \
                     config fragments and no executable"
                        .to_owned(),
                )
            }
            (PluginShape::ConfPack, None) => None,
            (shape, None) => {
                return Err(format!(
                    "declares no `exec`; a `{shape}` is an executable, and only a \
                     `conf-pack` ships none"
                ))
            }
            (_, Some(exec)) if exec.trim().is_empty() => {
                return Err("declares an empty `exec`".to_owned())
            }
            (_, Some(exec)) => Some(dir.join(exec)),
        };

        let install = install_name(expected);
        let read = afkd_lang::manifest::read(&text, &install, manifest.shape)?;
        if let (PluginShape::Provider, Some(exec)) = (manifest.shape, exec.as_ref()) {
            let schema = Arc::new(read.schema.clone());
            for (kind, decl) in &schema.triggers {
                self.triggers.insert(
                    format!("{install}.{kind}"),
                    PluginKind::of(expected, kind, exec, decl, &schema, false),
                );
            }
            for (kind, decl) in &schema.workers {
                self.workers.insert(
                    format!("{install}.{kind}"),
                    PluginKind::of(expected, kind, exec, decl, &schema, true),
                );
            }
            if !(schema.actions.is_empty() && schema.withables.is_empty()) {
                self.actions.insert(
                    install.clone(),
                    ActionProvider {
                        plugin: expected.to_owned(),
                        install: install.clone(),
                        exec: exec.clone(),
                        proto: PROTO_V2,
                        schema,
                        state_dir: None,
                    },
                );
            }
        }
        // Read off the tree, since a `SKILL.md` already describes it, and after every refusal,
        // so a refused plugin supplies no skills.
        let skills = skills_in(&dir.join(SKILLS_SUBDIR));
        self.installed.push(InstalledPlugin {
            name: expected.to_owned(),
            version: manifest.version,
            proto: manifest.proto,
            shape: manifest.shape,
            source: manifest.source.into_inner(),
            kinds: read.listing,
            skills,
            exec,
            dir: dir.to_path_buf(),
            schema: read.schema,
            declares_build: manifest.build.is_some(),
            state_dir: None,
        });
        Ok(())
    }

    /// This set with every plugin's state directory under `root`, at its install name, stamped
    /// on each of its kinds, its action provider and its listing: what a child of it is
    /// handed. [`Plugins::load_from`] stamps none, so the install verbs, `validate` and
    /// `doctor` never need afkd's state directory.
    #[must_use]
    pub fn with_state_root(mut self, root: &Path) -> Self {
        for plugin in &mut self.installed {
            plugin.state_dir = Some(state_dir_under(root, &plugin.name));
        }
        for kind in self.triggers.values_mut().chain(self.workers.values_mut()) {
            kind.state_dir = Some(state_dir_under(root, &kind.plugin));
        }
        for provider in self.actions.values_mut() {
            provider.state_dir = Some(state_dir_under(root, &provider.plugin));
        }
        self
    }

    /// The plugin trigger kind `<install>.<kind>`, if one provides it.
    #[must_use]
    pub fn trigger(&self, kind: &str) -> Option<&PluginKind> {
        self.triggers.get(kind)
    }

    /// The plugin worker kind `<install>.<kind>`, if one provides it.
    #[must_use]
    pub fn worker(&self, kind: &str) -> Option<&PluginKind> {
        self.workers.get(kind)
    }

    /// Every provider declaring actions or withables, by install name.
    pub(crate) fn action_providers(&self) -> &BTreeMap<String, ActionProvider> {
        &self.actions
    }

    /// The installed plugins, in discovery (sorted-directory) order.
    #[must_use]
    pub fn installed(&self) -> &[InstalledPlugin] {
        &self.installed
    }

    /// The plugins whose manifest was refused, in discovery order.
    #[must_use]
    pub fn refused(&self) -> &[RefusedPlugin] {
        &self.refused
    }

    /// The installed plugin a config names `install`, so a flat `webui/` answers to
    /// `@local/webui`.
    #[must_use]
    pub fn installed_by_install_name(&self, install: &str) -> Option<&InstalledPlugin> {
        self.installed
            .iter()
            .find(|p| install_name(&p.name) == install)
    }

    /// Each plugin's name and its `skills` directory, present or not.
    #[must_use]
    pub fn skill_roots(&self) -> Vec<(String, PathBuf)> {
        self.installed
            .iter()
            .map(|p| (p.name.clone(), p.dir.join(SKILLS_SUBDIR)))
            .collect()
    }

    /// Every `<plugin>/<skill>` name supplied, exactly, so a typo in either half still warns.
    pub(crate) fn skill_names(&self) -> Vec<String> {
        self.installed
            .iter()
            .flat_map(|p| {
                p.skills
                    .iter()
                    .map(move |skill| format!("{}/{skill}", p.name))
            })
            .collect()
    }

    /// Every installed plugin as the language names it, a flat one as `@local/<name>`.
    pub(crate) fn lang_installed(&self) -> Vec<afkd_lang::InstalledPlugin> {
        self.installed
            .iter()
            .map(|p| afkd_lang::InstalledPlugin {
                name: install_name(&p.name),
                dir: p.dir.clone(),
                shape: p.shape,
            })
            .collect()
    }

    /// Every installed plugin's schema, by install name.
    pub(crate) fn lang_schemas(&self) -> BTreeMap<String, afkd_lang::PluginSchema> {
        self.installed
            .iter()
            .map(|p| (install_name(&p.name), p.schema.clone()))
            .collect()
    }

    /// This set with each plugin `staged` holds in place of its namesake here, kinds and
    /// actions included: what the config would load against once `update` places it. The
    /// installed version's kinds are removed first, so one the staged version drops does not
    /// resolve.
    pub(crate) fn with_staged(mut self, staged: Self) -> Self {
        let names: Vec<String> = staged.installed.iter().map(|p| p.name.clone()).collect();
        let replaced = |plugin: &str| names.iter().any(|name| name == plugin);
        self.triggers.retain(|_, kind| !replaced(&kind.plugin));
        self.workers.retain(|_, kind| !replaced(&kind.plugin));
        self.actions
            .retain(|_, provider| !replaced(&provider.plugin));
        for plugin in staged.installed {
            // In its namesake's place, so the set keeps discovery order.
            match self.installed.iter_mut().find(|p| p.name == plugin.name) {
                Some(slot) => *slot = plugin,
                None => self.installed.push(plugin),
            }
        }
        self.triggers.extend(staged.triggers);
        self.workers.extend(staged.workers);
        self.actions.extend(staged.actions);
        self
    }

    /// Whether nothing is installed: no plugin loaded and none refused.
    pub(crate) fn is_empty(&self) -> bool {
        self.installed.is_empty() && self.refused.is_empty()
    }
}

/// Where plugins are discovered, this host's `<config dir>/plugins`, and where their state
/// directories are, `<state dir>/plugin-state`. No plugins root is nothing installed. A daemon
/// resolves it once and hands it to every discovery after, so a test hands it one of its own.
#[derive(Debug, Clone, Default)]
pub struct PluginsRoot {
    /// The plugins root.
    plugins: Option<PathBuf>,
    /// The root of every plugin's state directory; with none, no plugin found here can start
    /// a child.
    state: Option<PathBuf>,
}

impl PluginsRoot {
    /// This host's `<config dir>/plugins` and `<state dir>/plugin-state`. The two anchors are
    /// read here, and an unresolvable one is no root.
    #[must_use]
    pub fn installed() -> Self {
        Self {
            plugins: afkd_wire::paths::config_dir()
                .map(|dir| dir.join(afkd_wire::paths::PLUGINS_SUBDIR_LEAF)),
            state: installed_state_root(),
        }
    }

    /// The plugins root at `dir`, which a test planted, with no state root.
    #[cfg(feature = "testutil")]
    #[must_use]
    pub fn at(dir: &Path) -> Self {
        Self {
            plugins: Some(dir.to_path_buf()),
            state: None,
        }
    }

    /// Loads the plugins under this root, every manifest fault beside them, each stamped with
    /// its state directory when there is a state root; no plugins root reads nothing.
    #[must_use]
    pub fn discover(&self) -> (Plugins, Vec<ConfigError>) {
        let Some(dir) = &self.plugins else {
            return (Plugins::default(), Vec::new());
        };
        let (plugins, faults) = Plugins::load_from(dir);
        match &self.state {
            Some(state) => (plugins.with_state_root(state), faults),
            None => (plugins, faults),
        }
    }
}

/// This host's root of the plugins' state directories, `<state dir>/plugin-state`, or `None`
/// when afkd's state directory cannot be named. Discovery and `uninstall` share it.
pub(crate) fn installed_state_root() -> Option<PathBuf> {
    afkd_wire::paths::state_dir().map(|dir| dir.join(afkd_wire::paths::PLUGIN_STATE_LEAF))
}

/// Plugin `plugin`'s state directory under `root`, at its install name, so a flat `inbox` is
/// `@local/inbox`.
pub(crate) fn state_dir_under(root: &Path, plugin: &str) -> PathBuf {
    root.join(install_name(plugin))
}

/// Makes the state directory `dir` a child is about to be handed, with every parent it lacks,
/// and holds it to `0700`, on every start, so a plugin placed by hand or before afkd made
/// these gets one too. A path there that is not a directory, a symlink included, is refused
/// rather than followed into a confined child's grant. Returns the directory.
///
/// # Errors
///
/// Returns the sentence the child's start fails with: that afkd's state directory cannot be
/// named (`None`), that the path is not a directory, or the I/O fault that kept it from being
/// made.
pub fn ensure_state_dir(dir: Option<&Path>) -> Result<PathBuf, String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    use afkd_wire::paths::{anchor_unset, Family};

    let dir = dir.ok_or_else(|| anchor_unset(Family::State))?;
    let unmade = |err: std::io::Error| {
        format!(
            "its state directory {} could not be made: {err}",
            dir.display()
        )
    };
    let made = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir);
    // Read the path itself, not what it points at: `mkdir` takes a symlink to a directory as
    // already there.
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(format!(
                "its state directory {} is not a directory",
                dir.display()
            ))
        }
        Err(err) => return Err(unmade(made.err().unwrap_or(err))),
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(unmade)?;
    Ok(dir.to_path_buf())
}

/// The manifest facts the install verbs read off one parse, through the same [`Manifest`]
/// parser so the two cannot drift. As written: at peek time the tree is still in staging.
#[derive(Debug)]
pub(crate) struct ManifestFacts {
    /// The name the manifest declares; [`install_name`] is its directory.
    pub(crate) name: String,
    /// The version `update` compares.
    pub(crate) version: String,
    /// What the plugin is.
    pub(crate) shape: PluginShape,
    /// The program, as written; whether it agrees with the shape is
    /// [`Plugins::load_from`]'s rule.
    pub(crate) exec: Option<String>,
    /// The byte range of the `source` value, quotes included, which install overwrites.
    pub(crate) source_span: std::ops::Range<usize>,
}

/// Reads the manifest at `path` for the install verbs, or the problem refusing it, in
/// [`Plugins::load_from`]'s words. Only its own coherence is judged here; the rest waits for
/// the staged tree.
pub(crate) fn manifest_facts(path: &Path) -> Result<ManifestFacts, String> {
    let text = std::fs::read_to_string(path).map_err(|err| format!("could not be read: {err}"))?;
    let manifest: Manifest = toml::from_str(&text).map_err(|err| one_line(&err.to_string()))?;
    if !speaks(manifest.proto) {
        return Err(unspoken(manifest.proto));
    }
    // Install meets the name before any directory exists, so it must refuse one no tree
    // could spell.
    if !is_plugin_name(&manifest.name) {
        return Err(format!(
            "declares name `{}`, which cannot be a plugin's path under the plugins root: \
             a name is one directory segment, or an `@scope/leaf` pair of them, so it may \
             not be empty, `.` or `..`, begin with a dot, or hold a `/` outside a scope",
            manifest.name
        ));
    }
    // A plugin arrives finished; a line asking this host to compile it is never run.
    if manifest.build.is_some() {
        return Err(BUILD_REFUSAL.to_owned());
    }
    Ok(ManifestFacts {
        name: manifest.name,
        version: manifest.version,
        shape: manifest.shape,
        exec: manifest.exec,
        source_span: manifest.source.span(),
    })
}

/// The install verbs' refusal of a manifest declaring the retired `build`.
pub(crate) const BUILD_REFUSAL: &str = "declares `build`, but afkd never builds a plugin: \
     publish the finished tree, holding only what it runs, and drop the line";

/// The scope an unscoped plugin is installed under.
const LOCAL_SCOPE: &str = "@local";

/// The name a plugin declaring `name` installs under: scoped as is, else `@local/<name>`.
pub(crate) fn install_name(name: &str) -> String {
    if name.starts_with('@') {
        name.to_owned()
    } else {
        format!("{LOCAL_SCOPE}/{name}")
    }
}

/// Whether a manifest declaring `manifest_name` may live at `installed`: its own name or its
/// [`install_name`]. Shared by discovery and `update`, so they agree.
pub(crate) fn same_plugin(installed: &str, manifest_name: &str) -> bool {
    manifest_name == installed || install_name(manifest_name) == installed
}

/// Whether `name` is a usable plugin name, `name` or `@scope/leaf`: exactly what a one- or
/// two-level tree can spell. `@a/b/c` leaves the leaf holding a separator, refused.
pub(crate) fn is_plugin_name(name: &str) -> bool {
    match name.split_once('/') {
        // A bare `@word` is a scope with no plugin in it.
        None => is_directory_name(name) && !name.starts_with('@'),
        Some((scope, leaf)) => {
            scope.starts_with('@')
                && scope.len() > 1
                && !leaf.starts_with('@')
                && is_directory_name(scope)
                && is_directory_name(leaf)
        }
    }
}

/// Whether `name` is usable as one directory segment.
fn is_directory_name(name: &str) -> bool {
    !name.is_empty()
        && name == name.trim()
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\0')
}

/// The directories directly under `dir`, sorted, so two hosts report the same faults in the
/// same order. An absent directory is nothing installed.
fn sorted_dirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// The skills a plugin supplies: each direct child of its `skills` holding a `SKILL.md`,
/// sorted. A child without one is skipped in silence.
fn skills_in(dir: &Path) -> Vec<String> {
    sorted_dirs(dir)
        .iter()
        .filter(|skill| skill.join(SKILL_MANIFEST_FILENAME).is_file())
        .map(|skill| file_name_of(skill))
        .collect()
}

/// The final component of `path`.
fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map_or_default(|name| name.to_string_lossy().into_owned())
}

/// Folds a multi-line complaint onto one line: `toml`'s three-line rendering loses its caret
/// rule.
pub(crate) fn one_line(problem: &str) -> String {
    problem
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty() && !line.starts_with('|') && !line.chars().all(|c| c == '^')
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// What `afk plugins` prints: the listing, and one fault per broken manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginsReport {
    /// The lines to print, header first.
    pub lines: Vec<String>,
    /// One `<manifest path>: <problem>` per fault, in discovery order; any is exit 1.
    pub faults: Vec<String>,
}

/// The column headers of the listing, in order.
const HEADERS: [&str; 5] = ["NAME", "VERSION", "SHAPE", "SUPPLIES", "SOURCE"];

/// What a plugin supplying neither a kind nor a skill prints under `SUPPLIES`.
const NO_SUPPLIES: &str = "—";

/// What one plugin supplies: its kinds, then `skill <name>` per skill, joined with `", "`.
fn supplies(row: &InstalledPlugin) -> String {
    let cells: Vec<String> = row
        .kinds
        .iter()
        .cloned()
        .chain(row.skills.iter().map(|skill| format!("skill {skill}")))
        .collect();
    if cells.is_empty() {
        NO_SUPPLIES.to_owned()
    } else {
        cells.join(", ")
    }
}

/// Composes the `afk plugins` listing from what is installed under one root: the plugins that
/// load and the ones that do not, merged in directory order.
pub(crate) fn render_plugins(plugins: &Plugins, faults: &[ConfigError]) -> PluginsReport {
    let loaded = plugins.installed().len();
    let refused = plugins.refused().len();
    let total = loaded + refused;
    let mut lines = Vec::with_capacity(total + 2);
    lines.push(if plugins.is_empty() {
        "afkd: no plugins installed".to_owned()
    } else {
        let tail = match refused {
            0 => String::new(),
            1 => ", 1 does not load".to_owned(),
            n => format!(", {n} do not load"),
        };
        format!(
            "afkd: {total} plugin{} installed{tail}",
            afkd_wire::runs::plural(total)
        )
    });

    let mut rows: Vec<(&Path, [String; 5])> = plugins
        .installed()
        .iter()
        .map(|row| {
            (
                row.dir.as_path(),
                [
                    row.name.clone(),
                    row.version.clone(),
                    row.shape.to_string(),
                    supplies(row),
                    row.source.clone(),
                ],
            )
        })
        .chain(plugins.refused().iter().map(|row| {
            let none = || NO_SUPPLIES.to_owned();
            (
                row.dir.as_path(),
                [
                    row.name.clone(),
                    none(),
                    none(),
                    none(),
                    row.source.clone().unwrap_or_else(none),
                ],
            )
        }))
        .collect();
    // Each list is in directory order, so sorting by directory merges them.
    rows.sort_by(|a, b| a.0.cmp(b.0));
    let table: Vec<[String; 5]> = rows.into_iter().map(|(_, row)| row).collect();
    if !table.is_empty() {
        lines.extend(afkd_wire::runs::table(&HEADERS, &table));
    }

    PluginsReport {
        lines,
        faults: faults.iter().map(fault_line).collect(),
    }
}

/// One fault as `afk plugins` reports it: the manifest path, then the problem.
fn fault_line(error: &ConfigError) -> String {
    match error {
        ConfigError::PluginManifest { path, problem } => {
            format!("{}: {problem}", path.display())
        }
        other => other.to_string(),
    }
}

/// The `afk plugins` backend: discover and list what is installed here. Purely local, so
/// not a `query_*`; an absent root is zero rows, exit 0.
#[must_use]
pub fn installed_plugins() -> PluginsReport {
    let (plugins, faults) = PluginsRoot::installed().discover();
    render_plugins(&plugins, &faults)
}

#[cfg(test)]
mod tests {
    use unicode_width::UnicodeWidthStr;

    use super::*;

    /// Plants `<root>/<dir>/afkd-plugin.toml` with `body`. `dir` is the directory name, so a
    /// test can deliberately make it disagree with the manifest's `name`.
    fn plant(root: &Path, dir: &str, body: &str) {
        let home = root.join(dir);
        std::fs::create_dir_all(&home).expect("plugin dir");
        std::fs::write(home.join(MANIFEST_FILENAME), body).expect("manifest");
    }

    /// Plants one skill inside the plugin at `<root>/<dir>`: `skills/<skill>/SKILL.md` with
    /// `body` as its text, the layout a plugin supplies skills through (ADR-0082
    /// §1).
    fn plant_skill(root: &Path, dir: &str, skill: &str, body: &str) {
        let home = root.join(dir).join(SKILLS_SUBDIR).join(skill);
        std::fs::create_dir_all(&home).expect("skill dir");
        std::fs::write(home.join(SKILL_MANIFEST_FILENAME), body).expect("SKILL.md");
    }

    /// A realistic skill manifest: ADR-0044 frontmatter with a host tool, then prose — the
    /// shape a real skill ships, not an empty marker file.
    fn skill_body(name: &str) -> String {
        format!(
            "---\nname: {name}\ndescription: What {name} is for.\n\
             requires-executables: [python3]\n---\n\n# {name}\n\nDo the thing.\n"
        )
    }

    /// A realistic provider manifest: a unit-driven main trigger with two required
    /// credentials, a `list` filter and a duration-typed poll interval, plus a worker kind
    /// with a duration of its own — the shape a real out-of-tree provider would ship, not a
    /// one-key placeholder.
    fn linear_manifest() -> String {
        r#"
name = "linear"
version = "0.3.1"
proto = 2
shape = "provider"
source = "https://github.com/example/afkd-linear"
exec = "afkd-linear"

[[kind]]
name = "linear"
role = "trigger"
main = true

  [[kind.setting]]
  name = "api_key"
  type = "str"
  required = true

  [[kind.setting]]
  name = "team"
  type = "str"
  required = true

  [[kind.setting]]
  name = "label"
  type = "list[str]"

  [[kind.setting]]
  name = "every"
  type = "duration"

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" } ]

[[kind]]
name = "bot"
role = "worker"

  [[kind.setting]]
  name = "model"
  type = "str"

  [[kind.setting]]
  name = "think_time"
  type = "duration"
"#
        .to_owned()
    }

    /// A realistic companion manifest: a web UI with a required port, a plain count, a
    /// duration-typed refresh and a `list` allow-list — the shape a real out-of-tree
    /// companion would ship, not a one-key placeholder.
    fn companion_manifest() -> String {
        r#"
name = "webui"
version = "0.1.0"
proto = 2
shape = "companion"
source = "https://github.com/example/afkd-webui"
exec = "webui"

[config]

  [[config.setting]]
  name = "port"
  type = "int"
  required = true

  [[config.setting]]
  name = "log_lines"
  type = "int"

  [[config.setting]]
  name = "refresh"
  type = "duration"

  [[config.setting]]
  name = "allow"
  type = "list[str]"
"#
        .trim_start()
        .to_owned()
    }

    fn load(root: &Path) -> (Plugins, Vec<ConfigError>) {
        Plugins::load_from(root)
    }

    /// Every installed plugin's name, in discovery order — what a fault test's message
    /// shows when the set is not the expected one.
    fn names(plugins: &Plugins) -> Vec<&str> {
        plugins
            .installed()
            .iter()
            .map(|p| p.name.as_str())
            .collect()
    }

    /// The problem sentence of the single fault `load` raised, or a panic naming what it
    /// raised instead — every fault assertion below reads through this, so a test that
    /// meant one fault cannot pass on three.
    fn one_problem(faults: &[ConfigError]) -> String {
        match faults {
            [ConfigError::PluginManifest { problem, .. }] => problem.clone(),
            other => panic!("expected exactly one manifest fault, got {other:?}"),
        }
    }

    /// The manifest path a fault is located at — what tells a scope's own fault from the
    /// faults of the plugins inside it.
    fn fault_path(fault: &ConfigError) -> PathBuf {
        match fault {
            ConfigError::PluginManifest { path, .. } => path.clone(),
            other => panic!("expected a manifest fault, got {other:?}"),
        }
    }

    #[test]
    fn a_valid_provider_manifest_is_discovered() {
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "@acme/kanban",
            &crate::testutil::manifest_v2::kanban_fixture("@acme/kanban"),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");

        let kanban = plugins
            .installed_by_install_name("@acme/kanban")
            .expect("listed");
        assert_eq!(kanban.proto, PROTO_V2);
        assert_eq!(
            kanban.kinds,
            [
                "service kanban",
                "service kanban.pr",
                "agent kanban.fast",
                "action kanban.move_to",
                "withable kanban.lock",
            ]
        );
        let exec = tmp.path().join("@acme/kanban/afkd-kanban");
        assert_eq!(kanban.exec.as_ref(), Some(&exec));
        let schema = &kanban.schema;
        assert_eq!(schema.main.as_deref(), Some("card"));
        // Its kinds live in its own namespace: a trigger kind is reached as the
        // `<install>.<kind>` a lowered service names, a worker kind as the one a lowered
        // agent names, never bare.
        assert!(plugins.trigger("card").is_none() && plugins.worker("fast").is_none());
        let card = plugins
            .trigger("@acme/kanban.card")
            .expect("the main trigger kind, by install");
        assert_eq!(
            (card.plugin.as_str(), card.kind.as_str(), card.proto),
            ("@acme/kanban", "card", PROTO_V2)
        );
        assert_eq!(card.exec, exec);
        assert_eq!(&*card.schema, schema);
        // The one `list`-typed key is repeatable on the wire; a hook slot is code, not a
        // setting, and is no key at all.
        assert_eq!(card.repeatable, ["labels"]);
        for hook in ["on_claim", "on_done", "on_park", "on_fail"] {
            assert!(!card.repeatable.iter().any(|key| key == hook));
        }
        // A `list[T]?` key is repeatable as a `list[T]` one is.
        let optional = afkd_lang::manifest::read(
            &crate::testutil::manifest_v2::kanban_fixture("@acme/kanban")
                .replace("type = \"list[enum]\"", "type = \"list[enum]?\""),
            "@acme/kanban",
            PluginShape::Provider,
        )
        .expect("the fixture with an optional list reads")
        .schema;
        let optional = Arc::new(optional);
        let kind = PluginKind::of(
            "@acme/kanban",
            "card",
            &exec,
            &optional.triggers["card"],
            &optional,
            false,
        );
        assert_eq!(kind.repeatable, ["labels"]);
        assert!(plugins.trigger("@acme/kanban.pr").is_some());
        assert!(
            plugins.trigger("@acme/kanban.fast").is_none(),
            "a worker is no trigger"
        );

        let fast = plugins
            .worker("@acme/kanban.fast")
            .expect("the worker kind, by install");
        assert_eq!(
            (fast.plugin.as_str(), fast.kind.as_str(), fast.proto),
            ("@acme/kanban", "fast", PROTO_V2)
        );
        assert_eq!(fast.exec, exec);
        assert!(
            Arc::ptr_eq(&fast.schema, &card.schema),
            "one schema, shared"
        );
        assert!(
            plugins.worker("@acme/kanban.card").is_none(),
            "a trigger is no worker"
        );
    }

    #[test]
    fn a_placed_manifest_still_declaring_build_keeps_loading() {
        // An older afkd installed plugins as source, `build` line and all. The line is
        // retired, but a daemon must not lose those plugins before they are updated: a
        // provider and a conf pack carrying one load, at a string or any other value type,
        // and say they declare it, so `update` knows they were installed as source.
        let tmp = tempfile::tempdir().expect("tempdir");
        let legacy = linear_manifest().replace(
            "exec = \"afkd-linear\"\n",
            "build = \"cargo build --release --locked\"\nexec = \"target/release/afkd-linear\"\n",
        );
        plant(tmp.path(), "linear", &legacy);
        plant(
            tmp.path(),
            "notes",
            &format!("{}build = [\"make\", \"-j8\"]\n", notes_pack_manifest()),
        );
        plant(
            tmp.path(),
            "media",
            &linear_manifest().replacen("name = \"linear\"", "name = \"media\"", 1),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        let declares = |name: &str| {
            plugins
                .installed()
                .iter()
                .find(|plugin| plugin.name == name)
                .unwrap_or_else(|| panic!("{name} is listed"))
                .declares_build
        };
        assert!(declares("linear") && declares("notes"));
        assert!(!declares("media"), "a finished manifest declares none");
        assert_eq!(
            plugins
                .trigger("@local/linear.linear")
                .map(|kind| kind.exec.clone()),
            Some(tmp.path().join("linear/target/release/afkd-linear")),
            "a legacy provider's kinds still register at its old exec"
        );
    }

    #[test]
    fn what_is_not_a_plugin_is_silent() {
        // ADR-0082 §9: an editor backup, a stray checkout, a plain file is not a plugin and
        // not a fault — at the root, inside a scope, and inside a plugin's `skills/`. The
        // tier is opt-in and nothing creates it, so an absent root is silence too, and the
        // bounds are exact: two levels of plugins, one of skills.
        /// A row: what it plants, how, and each plugin it must load with the skills it lists.
        type Row = (
            &'static str,
            fn(&Path),
            &'static [(&'static str, &'static [&'static str])],
        );
        let rows: [Row; 4] = [
            ("an absent root", |_| {}, &[]),
            (
                "a backup directory and a stray file beside a plugin",
                |root| {
                    std::fs::create_dir_all(root.join("linear.bak")).expect("dir");
                    std::fs::write(root.join("README.md"), "not a plugin").expect("file");
                    plant(root, "linear", &linear_manifest());
                },
                &[("@local/linear", &[])],
            ),
            (
                "an empty scope, a pluginless scope and a manifest three deep",
                |root| {
                    std::fs::create_dir_all(root.join("@empty")).expect("empty scope");
                    std::fs::create_dir_all(root.join("@testplugs").join("webui.bak"))
                        .expect("a manifest-less directory in a scope");
                    plant(root, "@a/b/c", &companion_manifest());
                },
                &[],
            ),
            (
                "a backup, a stray file and a nested SKILL.md under skills/",
                |root| {
                    plant(root, "linear", &linear_manifest());
                    plant_skill(root, "linear", "triage", &skill_body("triage"));
                    let skills = root.join("linear/skills");
                    std::fs::create_dir_all(skills.join("triage.bak")).expect("backup dir");
                    std::fs::write(skills.join("notes.txt"), "scratch\n").expect("stray");
                    std::fs::create_dir_all(skills.join("deep/inner")).expect("deep dir");
                    std::fs::write(skills.join("deep/inner/SKILL.md"), skill_body("inner"))
                        .expect("deep SKILL.md");
                },
                &[("@local/linear", &["triage"])],
            ),
        ];
        for (label, setup, want) in rows {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().join("plugins");
            setup(&root);
            let (plugins, faults) = load(&root);
            assert!(faults.is_empty(), "{label}: {faults:?}");
            assert_eq!(
                plugins.installed().len(),
                want.len(),
                "{label}: {:?}",
                names(&plugins)
            );
            for (name, skills) in want {
                let found = plugins.installed_by_install_name(name);
                assert_eq!(found.expect(name).skills, *skills, "{label}");
            }
        }
    }

    #[test]
    fn every_discovery_refusal_names_its_manifest_and_cause() {
        // A refused manifest contributes nothing — no listing, no kind — and its one-line
        // fault is located at the manifest itself. The name IS the path it lives at (it is
        // what `uninstall`/`update` take), so a name/path mismatch is refused naming both,
        // scope included. A parser or schema complaint is the parser's own (it names the
        // line, the column, the field), folded onto one line for the card.
        enum Says {
            Exactly(String),
            Naming(&'static [&'static str]),
        }
        let unusable = |path: &str| {
            Says::Exactly(format!(
                "lives at `{path}` under the plugins root, which is not a usable plugin \
                 name: a scope is `@` followed by a name, and holds one level of \
                 directories that may not themselves begin with `@` or a dot"
            ))
        };
        let renamed = |path: &str| {
            companion_manifest().replace("name = \"webui\"", &format!("name = \"{path}\""))
        };
        let protocol = |proto: u32| {
            Says::Exactly(format!(
                "declares plugin protocol {proto}; this afkd requires manifest v2 (proto = 2)"
            ))
        };
        let no_exec = |shape: &str, dir: &str| {
            format!(
                "name = \"{dir}\"\nversion = \"1.0.0\"\nproto = 2\nshape = \"{shape}\"\n\
                 source = \"/home/u/src/afkd-{dir}\"\n"
            )
        };
        let rows: Vec<(&str, &str, String, Says)> = vec![
            (
                "an unparseable manifest",
                "linear",
                "name = \"linear\"\nversion = 0.3.1 broken\n".into(),
                Says::Naming(&["parse"]),
            ),
            // `version` rather than `exec`, which is required for two shapes out of three
            // and so is a rule `load_one` states rather than one the schema can.
            (
                "a missing field",
                "linear",
                "name = \"linear\"\nproto = 2\nshape = \"provider\"\nsource = \"/src\"\n\
                 exec = \"afkd-linear\"\n"
                    .into(),
                Says::Naming(&["version"]),
            ),
            // ADR-0069: the retired `front-end` spelling is refused, not aliased — the same
            // unknown-variant fault any misspelling gets, naming the three legal ones.
            (
                "an unknown shape",
                "webui",
                companion_manifest().replace("shape = \"companion\"", "shape = \"front-end\""),
                Says::Naming(&["provider", "companion", "conf-pack"]),
            ),
            // A proto 1 manifest — untyped `[[trigger]]` lists, a nested `[[trigger.block]]`
            // lifecycle vocabulary, a `[[command]]` and a companion-style `[config]` list —
            // and any other protocol this build does not speak. Both integers are named, so
            // an operator can tell "upgrade afkd" from "upgrade the plugin".
            ("proto 1", "linear", PROTO_1.into(), protocol(1)),
            (
                "proto 3",
                "linear",
                linear_manifest().replace("proto = 2", "proto = 3"),
                protocol(3),
            ),
            (
                "a name that is not its directory",
                "linear-trigger",
                linear_manifest(),
                Says::Exactly(
                    "declares name `linear`, but it lives at `linear-trigger` under the \
                     plugins root"
                        .into(),
                ),
            ),
            (
                "a flat manifest naming itself under @local",
                "kanban",
                crate::testutil::manifest_v2::kanban_fixture("@local/kanban"),
                Says::Exactly(
                    "declares name `@local/kanban`, but it lives at `kanban` under the \
                     plugins root"
                        .into(),
                ),
            ),
            (
                "a scoped name that disagrees with its path",
                "@testplugs/webui",
                renamed("@other/webui"),
                Says::Exactly(
                    "declares name `@other/webui`, but it lives at `@testplugs/webui` under \
                     the plugins root"
                        .into(),
                ),
            ),
            // The walk refuses exactly what the grammar refuses: each of these would
            // otherwise pass the name-equals-path check and load under a name nothing may
            // spell — a second `@`, a dot-leader, and a scope that is nothing but its sigil.
            (
                "a second @",
                "@testplugs/@webui",
                renamed("@testplugs/@webui"),
                unusable("@testplugs/@webui"),
            ),
            (
                "a dot-leader",
                "@testplugs/.webui",
                renamed("@testplugs/.webui"),
                unusable("@testplugs/.webui"),
            ),
            (
                "a bare sigil scope",
                "@/webui",
                renamed("@/webui"),
                unusable("@/webui"),
            ),
            // The text type is `str`: a handle field typed `string` refuses the whole plugin,
            // naming the field and the word to write.
            (
                "a handle field typed string",
                "@local/kanban",
                crate::testutil::manifest_v2::kanban_fixture("@local/kanban").replacen(
                    "{ name = \"url\", type = \"str\" }",
                    "{ name = \"url\", type = \"string\" }",
                    1,
                ),
                Says::Exactly(
                    "declares field `url` on handle `Card` with type `string`; a type is int, \
                     float, bool, str, duration, time, list[T], map[str, T] or T?; write `str`"
                        .into(),
                ),
            ),
            // A list is `list`: a handle field typed `List[…]` refuses the whole plugin too.
            (
                "a handle field typed List",
                "@local/kanban",
                crate::testutil::manifest_v2::kanban_fixture("@local/kanban").replacen(
                    "{ name = \"title\", type = \"str\" }",
                    "{ name = \"titles\", type = \"List[str]\" }",
                    1,
                ),
                Says::Exactly(
                    "declares field `titles` on handle `Card` with type `List[str]`; a type is \
                     int, float, bool, str, duration, time, list[T], map[str, T] or T?; write \
                     `list[str]`"
                        .into(),
                ),
            ),
            // An action returns a type a manifest writes: one that is not refuses the whole
            // plugin at load, naming what a type may be and the handle types it declares.
            (
                "an action returning a type that is not one",
                "@local/kanban",
                crate::testutil::manifest_v2::kanban_fixture("@local/kanban").replacen(
                    "[[action]]\nname = \"move_to\"\n",
                    "[[action]]\nname = \"move_to\"\nreturns = \"Crad\"\n",
                    1,
                ),
                Says::Exactly(
                    "declares action `move_to` returning type `Crad`; a type is int, float, \
                     bool, str, duration, time, list[T], map[str, T], T? or a handle type it \
                     declares (Card, Pull_Request)"
                        .into(),
                ),
            ),
            (
                "an action returning a list of a type that is not one",
                "@local/kanban",
                crate::testutil::manifest_v2::kanban_fixture("@local/kanban").replacen(
                    "[[action]]\nname = \"move_to\"\n",
                    "[[action]]\nname = \"move_to\"\nreturns = \"list[Crad]\"\n",
                    1,
                ),
                Says::Exactly(
                    "declares action `move_to` returning type `list[Crad]`; a type is int, \
                     float, bool, str, duration, time, list[T], map[str, T], T? or a handle type \
                     it declares (Card, Pull_Request)"
                        .into(),
                ),
            ),
            // A conf pack ships config fragments and nothing else (ADR-0082 §8): an `exec`
            // is a protocol it does not speak.
            (
                "a conf pack with an exec",
                "notes",
                format!("{}exec = \"afkd-notes\"\n", notes_pack_manifest()),
                Says::Exactly(
                    "declares `exec`, but its shape is `conf-pack`; a conf pack ships config \
                     fragments and no executable"
                        .into(),
                ),
            ),
            (
                "a conf pack with a kind",
                "notes",
                format!(
                    "{}\n[[kind]]\nname = \"notes\"\nrole = \"trigger\"\n",
                    notes_pack_manifest()
                ),
                Says::Exactly(
                    "declares kinds, actions, withables, handle types, enums or structs, but its \
                     shape is `conf-pack`; only a `provider` provides them"
                        .into(),
                ),
            ),
            // `exec` is shape-conditional, not optional: the two shapes that ARE an
            // executable are refused without one, by afkd's own sentence.
            (
                "a provider with no exec",
                "linear",
                no_exec("provider", "linear"),
                Says::Exactly(
                    "declares no `exec`; a `provider` is an executable, and only a \
                     `conf-pack` ships none"
                        .into(),
                ),
            ),
            (
                "a companion with no exec",
                "webui",
                no_exec("companion", "webui"),
                Says::Exactly(
                    "declares no `exec`; a `companion` is an executable, and only a \
                     `conf-pack` ships none"
                        .into(),
                ),
            ),
            // A blank `exec` is a typo, not an absent field.
            (
                "a blank exec",
                "linear",
                linear_manifest().replace("exec = \"afkd-linear\"", "exec = \"   \""),
                Says::Exactly("declares an empty `exec`".into()),
            ),
        ];
        for (label, dir, manifest, says) in rows {
            let tmp = tempfile::tempdir().expect("tempdir");
            plant(tmp.path(), dir, &manifest);
            plant_skill(tmp.path(), dir, "triage", &skill_body("triage"));
            let (plugins, faults) = load(tmp.path());
            let problem = one_problem(&faults);
            assert!(!problem.contains('\n'), "{label}: one line, got: {problem}");
            match says {
                Says::Exactly(sentence) => assert_eq!(problem, sentence, "{label}"),
                Says::Naming(words) => {
                    for word in words {
                        assert!(problem.to_lowercase().contains(word), "{label}: {problem}");
                    }
                }
            }
            assert_eq!(
                fault_path(&faults[0]),
                tmp.path().join(dir).join(MANIFEST_FILENAME),
                "{label}"
            );
            // Refused, so nothing loads, though the plugin is still recorded as installed.
            assert_eq!(
                plugins.installed(),
                [] as [InstalledPlugin; 0],
                "{label}: {:?}",
                names(&plugins)
            );
            for kind in ["linear", "@local/linear.linear", "@local/notes.notes"] {
                assert!(plugins.trigger(kind).is_none(), "{label}: {kind} resolves");
            }
        }

        // The worst-of-three silence, gone: a plugin placed where a scope goes is named,
        // located at its own manifest — and it does not swallow the scope's good plugins.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "@testplugs", &companion_manifest());
        plant(
            tmp.path(),
            "@testplugs/linear",
            &linear_manifest().replacen("name = \"linear\"", "name = \"@testplugs/linear\"", 1),
        );
        let (plugins, faults) = load(tmp.path());
        assert_eq!(
            one_problem(&faults),
            "sits directly inside `@testplugs`; a directory whose name begins with `@` is \
             a scope and holds plugins, not a manifest"
        );
        assert_eq!(
            fault_path(&faults[0]),
            tmp.path().join("@testplugs").join(MANIFEST_FILENAME)
        );
        assert!(
            plugins
                .installed_by_install_name("@testplugs/linear")
                .is_some(),
            "the scope's good plugin still loads: {:?}",
            names(&plugins)
        );
    }

    /// A proto 1 manifest, the shape every pre-v2 plugin shipped.
    const PROTO_1: &str = r#"
name = "linear"
version = "0.2.0"
proto = 1
shape = "provider"
source = "https://github.com/example/afkd-linear"
exec = "afkd-linear"

[[trigger]]
kind = "linear"
settings = ["api_key", "team", "label", "on_done"]
required = ["api_key", "team"]
repeatable = ["label"]

[[trigger.block]]
path = "on_done"
settings = ["add_label", "comment"]
repeatable = ["add_label"]

[[command]]
verb = "comment"
settings = ["body"]
required = ["body"]

[config]
settings = ["port"]
"#;

    #[test]
    fn a_proto_2_companion_carries_its_exec_and_typed_config() {
        // A companion's settings are typed by its manifest's `[config]`, a wide-glyph
        // default among them, and what a config's checker reads is that schema.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "@examples/web_ui",
            "name = \"@examples/web_ui\"\nversion = \"0.2.0\"\nproto = 2\n\
             shape = \"companion\"\nsource = \"/src/web_ui\"\nexec = \"web_ui\"\n\
             [[config.setting]]\nname = \"port\"\ntype = \"int\"\nrequired = true\n\
             [[config.setting]]\nname = \"allow\"\ntype = \"list[str]\"\n\
             [[config.setting]]\nname = \"refresh\"\ntype = \"duration\"\ndefault = \"1m\"\n\
             [[config.setting]]\nname = \"title\"\ntype = \"str\"\ndefault = \"監視 — afkd\"\n",
        );
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        let web = plugins
            .installed_by_install_name("@examples/web_ui")
            .expect("listed");
        assert_eq!(
            web.proto, PROTO_V2,
            "its `hello` speaks its manifest's proto"
        );
        assert_eq!(
            web.exec.as_ref(),
            Some(&tmp.path().join("@examples/web_ui/web_ui"))
        );
        let schema = plugins.lang_schemas();
        let typed = schema["@examples/web_ui"].config.as_ref().expect("typed");
        assert_eq!(typed.names(), ["port", "allow", "refresh", "title"]);
        assert_eq!(
            typed.key("title").and_then(|key| key.default.clone()),
            Some(afkd_lang::Value::Str("監視 — afkd".into()))
        );
    }

    #[test]
    fn an_unscoped_manifest_lives_under_local_and_a_flat_one_still_loads() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Where `afk install` puts an unscoped plugin: the manifest keeps its bare name.
        plant(
            tmp.path(),
            "@local/kanban",
            &crate::testutil::manifest_v2::kanban_fixture("kanban"),
        );
        // A flat plugin, placed straight under the plugins root.
        plant(tmp.path(), "webui", &companion_manifest());
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        assert_eq!(names(&plugins), ["@local/kanban", "webui"]);
        assert_eq!(
            plugins
                .trigger("@local/kanban.card")
                .map(|k| k.plugin.as_str()),
            Some("@local/kanban")
        );
        let lang: Vec<String> = plugins
            .lang_installed()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(lang, ["@local/kanban", "@local/webui"]);
        // …and every name `lang_installed` gives resolves back through the install-name
        // lookup, the flat directory included.
        for install in &lang {
            assert!(
                plugins.installed_by_install_name(install).is_some(),
                "{install} resolves"
            );
        }
        assert_eq!(
            plugins
                .installed_by_install_name("@local/webui")
                .map(|p| p.name.as_str()),
            Some("webui")
        );
        assert_eq!(
            plugins
                .installed_by_install_name("@local/kanban")
                .map(|p| p.name.as_str()),
            Some("@local/kanban")
        );
        assert!(plugins.installed_by_install_name("webui").is_none());
        // Every plugin has a schema for a config's checker.
        assert_eq!(
            plugins.lang_schemas().keys().collect::<Vec<_>>(),
            ["@local/kanban", "@local/webui"]
        );
    }

    #[test]
    fn two_proto_2_plugins_may_share_a_leaf_and_their_kind_names() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for name in ["@acme/kanban", "@other/kanban"] {
            plant(
                tmp.path(),
                name,
                &crate::testutil::manifest_v2::kanban_fixture(name),
            );
        }
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        let schemas = plugins.lang_schemas();
        assert_eq!(
            schemas.keys().collect::<Vec<_>>(),
            ["@acme/kanban", "@other/kanban"]
        );
        // The same kinds, keys, actions and handle types; each passes its slots and takes in
        // its actions its own item handle, spelled by the shared leaf.
        let (acme, other) = (&schemas["@acme/kanban"], &schemas["@other/kanban"]);
        assert_eq!(acme.handles, other.handles);
        assert_eq!(
            acme.actions.keys().collect::<Vec<_>>(),
            other.actions.keys().collect::<Vec<_>>()
        );
        let card =
            |schema: &afkd_lang::PluginSchema| schema.actions["move_to"].params[0].ty.clone();
        assert_ne!(card(acme), card(other), "each takes its own plugin's Card");
        for (kind, trigger) in &acme.triggers {
            assert_eq!(
                trigger.settings.names(),
                other.triggers[kind].settings.names()
            );
        }
        let item = |schema: &afkd_lang::PluginSchema| schema.triggers["card"].on_run[1].ty.clone();
        assert_eq!(item(acme).to_string(), item(other).to_string());
        assert_ne!(item(acme), item(other));
    }

    #[test]
    fn a_manifest_may_live_at_its_name_or_its_install_name() {
        for (name, installed) in [
            ("inbox", "@local/inbox"),
            ("@acme/inbox", "@acme/inbox"),
            ("@local/inbox", "@local/inbox"),
        ] {
            assert_eq!(install_name(name), installed);
        }
        for (installed, manifest, same) in [
            ("x", "x", true),
            ("@local/x", "x", true),
            ("@acme/x", "@acme/x", true),
            ("x", "@local/x", false),
            ("@acme/x", "x", false),
            ("@local/x", "@acme/x", false),
            ("x", "y", false),
        ] {
            assert_eq!(
                same_plugin(installed, manifest),
                same,
                "manifest `{manifest}` at `{installed}`"
            );
        }
    }

    #[test]
    fn is_plugin_name_reads_the_two_level_grammar() {
        // The whole grammar a one- or two-level tree under the plugins root can spell —
        // including a non-ASCII name, which is a directory name like any other. A bare
        // `@word` is a **scope**, not a plugin, so it is refused even though it is a
        // perfectly good directory name: a scope holds plugins rather than being one.
        for (name, usable) in [
            ("webui", true),
            ("linear-bot", true),
            ("媒体", true),
            ("@testplugs/webui", true),
            ("@a/b", true),
            ("@testplugs/媒体", true),
            ("@", false),
            ("@a/", false),
            ("/x", false),
            ("a/b", false),
            ("@a/b/c", false),
            ("@a/.x", false),
            ("@a/@b", false),
            ("@foo", false),
            ("we\0bui", false),
            ("@testplugs/we\0bui", false),
            (" webui", false),
            ("webui ", false),
            ("", false),
            (".", false),
            ("..", false),
            (".hidden", false),
        ] {
            assert_eq!(is_plugin_name(name), usable, "{name:?}");
        }
    }

    #[test]
    fn manifest_facts_accepts_a_scoped_name_and_still_refuses_a_bare_separator() {
        // Install reads the name over discovery's own predicate, so the grammar an
        // operator can hand-place is the grammar the verbs place: `@scope/leaf` is a name
        // and everything outside §9's two levels is refused by one sentence.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join(MANIFEST_FILENAME);
        let named = |name: &str| {
            companion_manifest().replace("name = \"webui\"", &format!("name = \"{name}\""))
        };
        for name in ["@testplugs/webui", "@テスト/媒体", "@Linear/Bot", "webui"] {
            std::fs::write(&path, named(name)).expect("manifest");
            let facts = manifest_facts(&path)
                .unwrap_or_else(|problem| panic!("`{name}` is a name: {problem}"));
            assert_eq!(facts.name, name);
        }
        // And everything the two levels cannot spell keeps one diagnosis, which names the
        // grammar rather than a separator the grammar itself uses.
        for name in ["a/b", "@a/b/c", "@foo", ".hidden", "@/b", "@a/"] {
            std::fs::write(&path, named(name)).expect("manifest");
            let problem = manifest_facts(&path).expect_err(&format!("`{name}` is refused"));
            assert_eq!(
                problem,
                format!(
                    "declares name `{name}`, which cannot be a plugin's path under the \
                     plugins root: a name is one directory segment, or an `@scope/leaf` \
                     pair of them, so it may not be empty, `.` or `..`, begin with a dot, \
                     or hold a `/` outside a scope"
                )
            );
        }
    }

    #[test]
    fn three_broken_plugins_report_three_faults_and_the_good_one_still_loads() {
        // Collect-all, not first-fault: an operator fixes three manifests in one pass, and
        // a good plugin beside three broken ones still resolves its kind.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "aa_broken", "this is not toml at all {{{");
        plant(
            tmp.path(),
            "bb_skewed",
            &linear_manifest()
                .replacen("name = \"linear\"", "name = \"bb_skewed\"", 1)
                .replace("proto = 2", "proto = 9"),
        );
        // A typed table the manifest reader refuses: a trigger kind redeclaring a key every
        // service has.
        plant(
            tmp.path(),
            "cc_reserved",
            &linear_manifest()
                .replacen("name = \"linear\"", "name = \"cc_reserved\"", 1)
                .replace("name = \"api_key\"", "name = \"work_dir\""),
        );
        plant(tmp.path(), "linear", &linear_manifest());
        let (plugins, faults) = load(tmp.path());
        assert_eq!(faults.len(), 3, "{faults:?}");
        assert!(plugins.trigger("@local/linear.linear").is_some());
        assert_eq!(plugins.installed().len(), 1);
        // Sorted-directory order, so two hosts report the same faults in the same order.
        let paths: Vec<String> = faults
            .iter()
            .map(|f| match f {
                ConfigError::PluginManifest { path, .. } => path
                    .parent()
                    .and_then(|p| p.file_name())
                    .map_or_default(|n| n.to_string_lossy().into_owned()),
                other => panic!("unexpected fault: {other:?}"),
            })
            .collect();
        assert_eq!(paths, ["aa_broken", "bb_skewed", "cc_reserved"]);
        assert!(
            faults[2].to_string().contains("`work_dir`"),
            "the third is refused for its table: {}",
            faults[2]
        );
        // Each refused manifest at a usable name is also an entry, in the same order, with the
        // source its text records where that text still parses.
        let refused: Vec<(&str, Option<&str>)> = plugins
            .refused()
            .iter()
            .map(|entry| (entry.name.as_str(), entry.source.as_deref()))
            .collect();
        let source = Some("https://github.com/example/afkd-linear");
        assert_eq!(
            refused,
            [
                ("aa_broken", None),
                ("bb_skewed", source),
                ("cc_reserved", source)
            ]
        );
        assert_eq!(plugins.refused()[0].dir, tmp.path().join("aa_broken"));
    }

    #[test]
    fn a_scoped_plugin_is_refused_by_name_and_a_stray_manifest_or_bad_path_is_not() {
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "@acme/linear",
            &linear_manifest().replace("proto = 2", "proto = 9"),
        );
        // A manifest directly in a scope, and a path that is no usable name: faults, no entry.
        plant(tmp.path(), "@acme", &linear_manifest());
        plant(tmp.path(), "@acme/.hidden", &linear_manifest());
        let (plugins, faults) = load(tmp.path());
        assert_eq!(faults.len(), 3, "{faults:?}");
        assert_eq!(plugins.installed(), [] as [InstalledPlugin; 0]);
        let refused: Vec<&str> = plugins.refused().iter().map(|r| r.name.as_str()).collect();
        assert_eq!(refused, ["@acme/linear"]);
        assert_eq!(
            plugins.refused()[0].dir,
            tmp.path().join("@acme").join("linear")
        );
    }

    #[test]
    fn the_recorded_source_is_read_from_a_manifest_this_afkd_refuses() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let refused = linear_manifest().replacen("type = \"str\"", "type = \"string\"", 1);
        assert!(
            refused.contains("type = \"string\""),
            "the fixture has a str"
        );
        plant(tmp.path(), "linear", &refused);
        let path = tmp.path().join("linear").join(MANIFEST_FILENAME);
        let (plugins, _) = load(tmp.path());
        assert!(plugins.installed().is_empty(), "the manifest is refused");
        assert_eq!(
            recorded_source(&path).as_deref(),
            Some("https://github.com/example/afkd-linear")
        );
    }

    #[test]
    fn no_source_is_recorded_by_garbage_a_missing_key_a_blank_one_or_no_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "garbage", "this is not toml at all {{{");
        plant(
            tmp.path(),
            "keyless",
            "name = \"keyless\"\nversion = \"1\"\n",
        );
        plant(tmp.path(), "blank", "source = \"  \"\n");
        for dir in ["garbage", "keyless", "blank", "absent"] {
            let path = tmp.path().join(dir).join(MANIFEST_FILENAME);
            assert_eq!(recorded_source(&path), None, "{dir}");
        }
    }

    #[test]
    fn a_manifest_with_unknown_fields_still_loads() {
        // ADR-0082 §6: unknown fields on a known message are ignored, so `proto` stays the
        // one version gate and a newer plugin's extra key is not read as a skew. Unknown
        // tables are tolerated on the same terms — even ones spelled like an older
        // manifest's, which provide nothing.
        let tmp = tempfile::tempdir().expect("tempdir");
        let manifest = linear_manifest().replacen(
            "\n[[kind]]",
            "homepage = \"https://example.invalid\"\nfuture_knob = true\n\n[[kind]]",
            1,
        );
        plant(
            tmp.path(),
            "linear",
            &format!(
                "{manifest}\n[[trigger]]\nkind = \"linear-pr\"\nsettings = [\"repo\"]\n\
                 \n[[command]]\nverb = \"comment\"\n"
            ),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        assert_eq!(
            plugins.installed()[0].kinds,
            ["service linear", "agent linear.bot"]
        );
        assert!(plugins.trigger("linear-pr").is_none());
        assert!(plugins.trigger("@local/linear.linear-pr").is_none());
    }

    #[test]
    fn each_shape_ships_exec_and_kinds_as_its_rules_say() {
        // `exec` is `Some` **iff** the shape ships an executable, and only a provider
        // contributes kinds: a companion is run by the daemon, not resolved through a config
        // kind, and a conf pack is fragments and nothing afkd would ever spawn. Both are
        // still listed, so an operator can see what is installed. A companion with no
        // `[config]` table has no config schema, so its `hello` settings are `{}`.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "webui",
            companion_manifest()
                .split("\n[config]")
                .next()
                .expect("the header half"),
        );
        plant(tmp.path(), "linear", &linear_manifest());
        plant(tmp.path(), "notes", &notes_pack_manifest());
        // The fragments a pack actually ships, beside the manifest: they are data, and
        // discovery neither reads nor validates them.
        std::fs::write(
            tmp.path().join("notes").join("20_services.afk"),
            "import \"afkd\"; import \"svc:manual\"\n\nminutes :: service(manual) {\n  description \"会議ノート\"\n\n  \
             on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n",
        )
        .expect("fragment");
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        assert_eq!(plugins.installed().len(), 3);
        for installed in plugins.installed() {
            let provider = installed.shape == PluginShape::Provider;
            assert_eq!(
                installed.exec.is_some(),
                installed.shape != PluginShape::ConfPack,
                "{installed:?}"
            );
            assert_eq!(installed.kinds.is_empty(), !provider, "{installed:?}");
            assert_eq!(
                installed.schema.triggers.is_empty() && installed.schema.workers.is_empty(),
                !provider,
                "{installed:?}"
            );
        }
        let webui = plugins
            .installed_by_install_name("@local/webui")
            .expect("the table-less companion loads");
        assert_eq!(webui.shape.to_string(), "companion");
        assert_eq!(webui.exec.as_ref(), Some(&tmp.path().join("webui/webui")));
        assert!(webui.schema.config.is_none(), "{:?}", webui.schema.config);
        let notes = plugins
            .installed_by_install_name("@local/notes")
            .expect("the conf pack loads");
        assert_eq!(notes.shape.to_string(), "conf-pack");
        assert_eq!(notes.version, "1.2.0");
    }

    #[test]
    fn every_shape_supplies_the_skills_its_tree_carries() {
        // A skill is data, so the shape rules gating `exec` do not apply: a provider, a
        // companion and a conf-pack each supply one, and a conf-pack — the shape with no
        // executable at all — is the case that proves it.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "linear", &linear_manifest());
        plant_skill(tmp.path(), "linear", "triage", &skill_body("triage"));
        // Two skills under one plugin, planted out of order, to pin the sort.
        plant_skill(
            tmp.path(),
            "linear",
            "board-tour",
            &skill_body("board-tour"),
        );
        plant(tmp.path(), "webui", &companion_manifest());
        plant_skill(tmp.path(), "webui", "page-tour", &skill_body("page-tour"));
        plant(
            tmp.path(),
            "@testplugs/webui",
            &companion_manifest().replace("name = \"webui\"", "name = \"@testplugs/webui\""),
        );
        plant_skill(
            tmp.path(),
            "@testplugs/webui",
            "triage",
            &skill_body("triage"),
        );
        plant(
            tmp.path(),
            "recipes",
            &notes_pack_manifest().replace("name = \"notes\"", "name = \"recipes\""),
        );
        plant_skill(tmp.path(), "recipes", "notes-format", &skill_body("notes"));
        // The common case: a plugin with no `skills` directory at all.
        plant(
            tmp.path(),
            "plain",
            &companion_manifest().replace("webui", "plain"),
        );

        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        let skills_of = |name: &str| {
            plugins
                .installed_by_install_name(&install_name(name))
                .unwrap_or_else(|| panic!("{name} resolves"))
                .skills
                .clone()
        };
        assert_eq!(skills_of("linear"), ["board-tour", "triage"]);
        assert_eq!(skills_of("webui"), ["page-tour"]);
        assert_eq!(skills_of("@testplugs/webui"), ["triage"]);
        assert_eq!(skills_of("recipes"), ["notes-format"]);
        assert_eq!(skills_of("plain"), [] as [String; 0]);

        // The config-facing names: the plugin's own name, then the skill's — so the two
        // `webui`s (one scoped, one not) shipping a `triage` each are two distinct names
        // rather than a silent coin flip.
        assert_eq!(
            plugins.skill_names(),
            [
                "@testplugs/webui/triage",
                "linear/board-tour",
                "linear/triage",
                "recipes/notes-format",
                "webui/page-tour",
            ]
        );
        // One root per installed plugin, whether or not it carries skills: `plain`
        // contributes a directory that simply never exists.
        assert_eq!(
            plugins.skill_roots(),
            [
                (
                    "@testplugs/webui".to_owned(),
                    tmp.path().join("@testplugs/webui/skills")
                ),
                ("linear".to_owned(), tmp.path().join("linear/skills")),
                ("plain".to_owned(), tmp.path().join("plain/skills")),
                ("recipes".to_owned(), tmp.path().join("recipes/skills")),
                ("webui".to_owned(), tmp.path().join("webui/skills")),
            ]
        );
    }

    #[test]
    fn a_refused_manifest_supplies_no_skills() {
        // The skills read sits after every refusal, so a plugin afkd will not load cannot
        // reach a config through the back door of its `skills/` directory.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "linear",
            &linear_manifest().replace("proto = 2", "proto = 3"),
        );
        plant_skill(tmp.path(), "linear", "triage", &skill_body("triage"));

        let (plugins, faults) = load(tmp.path());
        assert_eq!(
            one_problem(&faults),
            "declares plugin protocol 3; this afkd requires manifest v2 (proto = 2)"
        );
        assert!(plugins.installed_by_install_name("@local/linear").is_none());
        assert!(
            plugins.skill_names().is_empty() && plugins.skill_roots().is_empty(),
            "a refused plugin supplies nothing a config can name"
        );
    }

    /// A realistic **conf-pack** manifest: no `exec`, no kinds — the whole
    /// payload is the `.conf` fragments beside it — with a comment and a tolerated unknown
    /// field, the way a real pack would ship one.
    fn notes_pack_manifest() -> String {
        r#"# afkd-notes — a working recipe for a note-taking board.
name = "notes"
version = "1.2.0"
proto = 2
shape = "conf-pack"
source = "https://github.com/example/afkd-notes"
# A field this afkd does not know. Tolerated on purpose (ADR-0082 §6).
homepage = "https://example.com/afkd-notes"
"#
        .to_owned()
    }

    #[test]
    fn the_listing_renders_realistic_rows() {
        // The adversarial fixture: CJK cells (two terminal cells per glyph) in a skill name
        // and a source path — a plugin's leaf is an ASCII identifier, so its NAME cell
        // cannot carry them — a 40-column name, a plugin supplying nothing at all, a
        // multi-kind row, a row mixing kinds with a skill, and a conf-pack whose only
        // supply is skills. Padding by `len()` rather than by terminal cells shears every
        // column right of the CJK cells — which a `foo`/`bar` fixture would never catch.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "media",
            &linear_manifest()
                .replacen("name = \"linear\"", "name = \"media\"", 1)
                .replace(
                    "https://github.com/example/afkd-linear",
                    "/home/u/src/媒体-linear",
                ),
        );
        let long = "afkd_plugin_with_a_very_long_name_here_x";
        assert_eq!(long.len(), 40);
        plant(
            tmp.path(),
            long,
            &linear_manifest().replacen("name = \"linear\"", &format!("name = \"{long}\""), 1),
        );
        plant(
            tmp.path(),
            "web",
            "name = \"web\"\nversion = \"1.0.0\"\nproto = 2\nshape = \"companion\"\n\
             source = \"/home/u/src/afkd-web\"\nexec = \"afkd-web\"\n",
        );
        // A skill beside the kinds, on the row whose glyphs are two cells wide: the cell
        // is one string, so a mis-measured skill shears the SOURCE column after it.
        plant_skill(tmp.path(), "media", "媒体-tour", &skill_body("媒体-tour"));
        // A conf-pack ships no executable and no kind, so skills are its whole supply —
        // the shape that proves the column is not provider-only.
        plant(tmp.path(), "notes", &notes_pack_manifest());
        plant_skill(
            tmp.path(),
            "notes",
            "notes-format",
            &skill_body("notes-format"),
        );
        plant_skill(tmp.path(), "notes", "board-tour", &skill_body("board-tour"));

        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");

        let report = render_plugins(&plugins, &faults);
        assert_eq!(report.lines[0], "afkd: 4 plugins installed");
        assert_eq!(report.faults, [] as [String; 0]);

        // Every cell begins in the same terminal **column** on every line. Measured by
        // locating each cell's own text and taking the display width of what precedes it —
        // padding by `len()` instead of by cells shifts the CJK row's later cells by two
        // columns per wide glyph, which is exactly what this catches.
        let offsets = |row: &str, cells: &[&str]| -> Vec<usize> {
            let mut from = 0usize;
            cells
                .iter()
                .map(|cell| {
                    let at = from
                        + row[from..]
                            .find(cell)
                            .unwrap_or_else(|| panic!("cell {cell:?} missing from row {row:?}"));
                    from = at + cell.len();
                    row[..at].width()
                })
                .collect()
        };
        let want = offsets(&report.lines[1], &HEADERS);
        assert!(
            want.windows(2).all(|pair| pair[0] < pair[1]),
            "the header's columns ascend: {want:?}"
        );
        let rows: [[&str; 5]; 4] = [
            [
                long,
                "0.3.1",
                "provider",
                "service afkd_plugin_with_a_very_long_name_here_x, \
                 agent afkd_plugin_with_a_very_long_name_here_x.bot",
                "https://github.com/example/afkd-linear",
            ],
            [
                "media",
                "0.3.1",
                "provider",
                "service media, agent media.bot, skill 媒体-tour",
                "/home/u/src/媒体-linear",
            ],
            [
                "notes",
                "1.2.0",
                "conf-pack",
                "skill board-tour, skill notes-format",
                "https://github.com/example/afkd-notes",
            ],
            [
                "web",
                "1.0.0",
                "companion",
                NO_SUPPLIES,
                "/home/u/src/afkd-web",
            ],
        ];
        for (row, cells) in report.lines[2..].iter().zip(rows) {
            assert_eq!(offsets(row, &cells), want, "sheared columns on row {row:?}");
        }
        // The header reads SUPPLIES, not KINDS, since a skill is not a kind.
        assert!(
            report.lines[1].contains("SUPPLIES") && !report.lines[1].contains("KINDS"),
            "{:?}",
            report.lines[1]
        );
        // The row supplying nothing at all says so rather than leaving a hole.
        assert!(
            report.lines.iter().any(|l| l.contains(NO_SUPPLIES)),
            "a plugin supplying nothing prints {NO_SUPPLIES}: {:?}",
            report.lines
        );
        // A multi-kind row lists both, joined — and the skill comes after the kinds.
        assert!(
            report
                .lines
                .iter()
                .any(|l| l.contains("service media, agent media.bot, skill 媒体-tour")),
            "{:?}",
            report.lines
        );
        // No line carries a trailing blank (the last column is written bare).
        for line in &report.lines {
            assert_eq!(line.trim_end(), line, "trailing blank on: {line:?}");
        }
    }

    #[test]
    fn a_refused_plugin_is_listed_in_directory_order_and_counted() {
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "alpha",
            &linear_manifest().replacen("name = \"linear\"", "name = \"alpha\"", 1),
        );
        // Refused for the setting type `string`, which the manifest does not accept (it is
        // `str`), between the two others.
        plant(
            tmp.path(),
            "mid",
            &linear_manifest()
                .replacen("name = \"linear\"", "name = \"mid\"", 1)
                .replacen("type = \"str\"", "type = \"string\"", 1),
        );
        plant(tmp.path(), "zed", "this is not toml at all {{{");

        let (plugins, faults) = load(tmp.path());
        assert_eq!(faults.len(), 2, "{faults:?}");
        let report = render_plugins(&plugins, &faults);
        assert_eq!(report.lines[0], "afkd: 3 plugins installed, 2 do not load");
        let cells: Vec<Vec<&str>> = report.lines[2..]
            .iter()
            .map(|line| line.split_whitespace().collect())
            .collect();
        assert_eq!(cells[0][..3], ["alpha", "0.3.1", "provider"]);
        assert_eq!(
            cells[1],
            [
                "mid",
                "—",
                "—",
                "—",
                "https://github.com/example/afkd-linear"
            ]
        );
        assert_eq!(cells[2], ["zed", "—", "—", "—", "—"]);
        assert_eq!(cells.len(), 3, "{:?}", report.lines);
        // The faults are the ones loading made, one per refused manifest.
        assert_eq!(report.faults.len(), 2);
        assert!(report.faults[0].contains("mid"), "{:?}", report.faults);
        assert!(report.faults[1].contains("zed"), "{:?}", report.faults);
    }

    #[test]
    fn nothing_installed_renders_one_line() {
        // The floor, at the renderer: a header and no table at all — never an empty
        // header row an operator would read as a broken listing.
        let tmp = tempfile::tempdir().expect("tempdir");
        let (plugins, faults) = load(tmp.path());
        let report = render_plugins(&plugins, &faults);
        assert_eq!(report.lines, vec!["afkd: no plugins installed".to_owned()]);
        assert_eq!(report.faults, [] as [String; 0]);
    }

    #[test]
    fn a_state_dir_is_made_0700_and_refused_unless_a_real_directory() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp
            .path()
            .join("state — 状態")
            .join(afkd_wire::paths::PLUGIN_STATE_LEAF);
        let mode = |path: &Path| {
            std::fs::symlink_metadata(path)
                .expect("the path is there")
                .permissions()
                .mode()
                & 0o777
        };

        // Absent, under parents that are absent too: made, every level `0700`.
        let fresh = root.join("@acme/kanban");
        assert_eq!(ensure_state_dir(Some(&fresh)), Ok(fresh.clone()));
        assert!(fresh.is_dir());
        for made in [&fresh, &root.join("@acme"), &root] {
            assert_eq!(mode(made), 0o700, "{}", made.display());
        }
        // Made again, with a file in it: kept as it is.
        std::fs::write(fresh.join("token.json"), "{}").expect("keep a file");
        assert_eq!(ensure_state_dir(Some(&fresh)), Ok(fresh.clone()));
        assert!(
            fresh.join("token.json").is_file(),
            "nothing in it is touched"
        );

        // An existing directory any user may read is held to `0700`.
        let open = root.join("@local/inbox");
        std::fs::create_dir_all(&open).expect("mk");
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert_eq!(ensure_state_dir(Some(&open)), Ok(open.clone()));
        assert_eq!(mode(&open), 0o700);

        // A regular file where the directory goes is refused, by name.
        let file = root.join("@acme/notes");
        std::fs::write(&file, "not a directory").expect("plant a file");
        assert_eq!(
            ensure_state_dir(Some(&file)),
            Err(format!(
                "its state directory {} is not a directory",
                file.display()
            ))
        );

        // A symlink to a real directory is refused and never followed: its target keeps
        // the mode it had.
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("mk");
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        let link = root.join("@acme/linked");
        std::os::unix::fs::symlink(&elsewhere, &link).expect("plant a symlink");
        assert_eq!(
            ensure_state_dir(Some(&link)),
            Err(format!(
                "its state directory {} is not a directory",
                link.display()
            ))
        );
        assert_eq!(mode(&elsewhere), 0o755, "the target is left alone");

        // No state directory to put it under.
        assert_eq!(
            ensure_state_dir(None),
            Err(afkd_wire::paths::anchor_unset(
                afkd_wire::paths::Family::State
            ))
        );
    }

    #[test]
    fn every_entry_is_stamped_with_its_install_names_state_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "@acme/kanban",
            &crate::testutil::manifest_v2::kanban_fixture("@acme/kanban"),
        );
        plant(
            tmp.path(),
            "inbox",
            &linear_manifest().replacen("name = \"linear\"", "name = \"inbox\"", 1),
        );
        let (plain, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        let root = tmp.path().join("plugin-state — 状態");
        let stamped = plain.clone().with_state_root(&root);

        // Every entry of a plugin is stamped with its one directory, the flat plugin's under
        // `@local`; a plain load stamps none.
        for (plugins, kanban, inbox) in [
            (&plain, None, None),
            (
                &stamped,
                Some(root.join("@acme/kanban")),
                Some(root.join("@local/inbox")),
            ),
        ] {
            assert_eq!(
                [
                    plugins
                        .trigger("@acme/kanban.card")
                        .and_then(|k| k.state_dir.clone()),
                    plugins
                        .worker("@acme/kanban.fast")
                        .and_then(|k| k.state_dir.clone()),
                    plugins.action_providers()["@acme/kanban"].state_dir.clone(),
                    plugins
                        .installed_by_install_name("@acme/kanban")
                        .and_then(|p| p.state_dir.clone()),
                ],
                [kanban.clone(), kanban.clone(), kanban.clone(), kanban]
            );
            assert_eq!(
                [
                    plugins
                        .trigger("@local/inbox.linear")
                        .and_then(|k| k.state_dir.clone()),
                    plugins
                        .worker("@local/inbox.bot")
                        .and_then(|k| k.state_dir.clone()),
                    plugins
                        .installed_by_install_name("@local/inbox")
                        .and_then(|p| p.state_dir.clone()),
                ],
                [inbox.clone(), inbox.clone(), inbox]
            );
        }
        assert!(!root.exists(), "stamping makes nothing");
    }
}
