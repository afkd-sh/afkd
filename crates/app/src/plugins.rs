//! The installed-plugin tier (ADR-0082): what is under `<config dir>/plugins`, read as
//! **data**.
//!
//! One directory per plugin, each holding an [`MANIFEST_FILENAME`] manifest that declares
//! who the plugin is, what shape it has, and — for a provider — which kinds, actions and
//! withables it supplies. [`ProviderRegistry`](crate::factories::ProviderRegistry) looks a
//! plugin kind up beside its compiled-in ones, so a config naming one resolves.
//!
//! **Manifest v2.** A manifest declares `proto = 2` and typed
//! `[[kind]]`/`[[action]]`/`[[withable]]` tables, read by [`crate::manifest_v2`] into the
//! schema a config's checker reads ([`Plugins::lang_schemas`]); any other `proto` is
//! refused. A provider's trigger and worker kinds are registered under `<install>.<kind>`
//! (`@acme/kanban.card`), the spelling a lowered service or agent names.
//!
//! **Unscoped plugins live under `@local`.** `afkd install` places a manifest named `inbox`
//! at `plugins/@local/inbox/`, listed as `@local/inbox` ([`install_name`]); discovery
//! accepts the bare name there ([`same_plugin`]). A flat `plugins/inbox/` placed before
//! `@local` existed still loads, as `inbox`.
//!
//! **The manifest is read, never run.** The schema is static in the file, so `validate`
//! and `doctor` answer "is this config well-formed, and can this host run it?" without
//! ever spawning a stranger's binary (ADR-0082 §8). Spawning is the trigger/worker
//! protocol's business, not this module's.
//!
//! It is read, and written in exactly **one** place: [`crate::install`] rewrites the
//! `source` value — that span alone, in a staging directory, before the plugin is ever
//! placed — so `update` can re-resolve where the plugin came from. Nothing else writes a
//! manifest, and nothing writes one that is already installed.
//!
//! [`load_from`](Plugins::load_from) is **pure over a path**: it takes the root to walk, and
//! names no vendor and no environment variable. [`Plugins::discover`] is the one-line wrapper that resolves the
//! real root through [`paths::plugins_dir`](crate::paths::plugins_dir), and only the
//! registry's discovery constructors reach it.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use unicode_width::UnicodeWidthStr;

use afkd_config::ConfigError;

use crate::manifest_v2;

/// The plugin protocol this build speaks (ADR-0082 §6), covering a manifest's format and
/// the wire its program speaks: manifest v2, the typed manifest of config language v2
/// (ADR-0083). Its **own** integer, deliberately not the control wire's: the two evolve
/// for different reasons, and a plugin author reads this one.
pub(crate) const PROTO_V2: u32 = 2;

/// Whether this build speaks plugin protocol `proto`.
pub(crate) fn speaks(proto: u32) -> bool {
    proto == PROTO_V2
}

/// The refusal of a manifest declaring a protocol this build does not speak.
fn unspoken(proto: u32) -> String {
    format!("declares plugin protocol {proto}; this afkd requires manifest v2 (proto = {PROTO_V2})")
}

/// The manifest file every installed plugin's directory must hold (ADR-0082 §9). A
/// directory without one is not a plugin — an editor backup or a stray checkout — and is
/// skipped in silence.
pub(crate) const MANIFEST_FILENAME: &str = "afkd-plugin.toml";

/// The directory inside a plugin that holds the skills it supplies (ADR-0082 amendment).
/// Its direct children are the skills, reachable from a config as `<plugin>/<skill>`.
const SKILLS_SUBDIR: &str = "skills";

/// The file whose presence makes a directory under [`SKILLS_SUBDIR`] a skill (ADR-0017
/// §2/§5) — the same marker resolution looks for, spelled here because discovery walks the
/// tree itself and the engine's copy is not reachable from this crate's walk.
const SKILL_MANIFEST_FILENAME: &str = "SKILL.md";

/// What an installed plugin *is* (ADR-0082 §8). Only a `provider` may declare kinds, and
/// only a `companion` may declare a `[config]` table; a `conf-pack` is listed and
/// otherwise inert in this slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Shape {
    /// Supplies trigger and/or worker kinds — the shape this slice resolves.
    Provider,
    /// A program the daemon runs **alongside itself** for as long as it runs — a web UI
    /// on a port, a notifier, an exporter. It runs whenever it is installed, configured by
    /// `plugins/@scope/name.afkd`, whose settings the manifest's `[config]` table types.
    Companion,
    /// Supplies configuration fragments.
    ConfPack,
}

impl fmt::Display for Shape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Shape::Provider => "provider",
            Shape::Companion => "companion",
            Shape::ConfPack => "conf-pack",
        })
    }
}

/// The manifest exactly as it is written, before any of afkd's own rules are applied.
///
/// Unknown fields are **tolerated** — the manifest takes the same posture ADR-0082 §6 sets
/// for the wire ("unknown fields on a known message are ignored"), and for the same reason:
/// `proto` is the one version gate, and denying a field would mask a skew verdict behind a
/// field name.
#[derive(Debug, Deserialize)]
struct Manifest {
    name: String,
    version: String,
    proto: u32,
    shape: Shape,
    /// Where the plugin was fetched from, carried **spanned**: the install verbs rewrite
    /// exactly this value's bytes — quotes included — when they record the source they
    /// resolved, so every comment, unknown field and key order in the file survives a
    /// write no TOML writer in this workspace could perform (there is none; `toml` is
    /// taken `parse`+`serde` only). Discovery reads it through
    /// [`Spanned::into_inner`](toml::Spanned::into_inner) and never sees the span.
    source: toml::Spanned<String>,
    /// The program the plugin *is*, relative to its own directory — **shape-conditional**,
    /// not optional. A `provider` or a `companion` without one is refused, and a
    /// `conf-pack` *with* one is refused too, because its whole payload is config
    /// fragments. The schema cannot express "required for two of three shapes", so it
    /// declares the field absent-able and [`Plugins::load_one`] says the rule.
    #[serde(default)]
    exec: Option<String>,
    /// The command that builds the executable from source, when the plugin is installed
    /// from a checkout. Declared in the schema — so `build = 42` is a named fault rather
    /// than a silently-ignored unknown field — rather than left to the tolerated-unknown
    /// rule above, which would accept any shape at all.
    #[serde(default)]
    build: Option<String>,
}

/// A provider's trigger or worker kind: what the registry builds a service's trigger, or a
/// plugin agent, from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PluginKind {
    /// The plugin that provides it — named in every message about this kind, so an
    /// operator knows which directory to look in.
    pub(crate) plugin: String,
    /// The kind as its manifest names it (`card`), the leaf of the `<install>.<kind>` it
    /// is registered under.
    pub(crate) kind: String,
    /// The plugin protocol its manifest declares, which its program's `hello` speaks.
    pub(crate) proto: u32,
    /// The program the trigger/worker protocols spawn for this kind: the manifest's
    /// `exec`, joined onto the plugin's own directory (ADR-0082 §8 — `exec` is relative
    /// to it). Read here and **never executed by discovery**, which is what keeps
    /// `validate` and `doctor` hermetic (§8); it is deliberately not canonicalized, so a
    /// plugin whose executable is not built yet still resolves and fails at *use*, where
    /// the operator can see why.
    pub(crate) exec: PathBuf,
    /// The `list`-typed settings, each an array on the wire at any count — a list of one
    /// is still a list.
    pub(crate) repeatable: Vec<String>,
    /// The typed schema of the plugin that provides it, whose trigger hooks call the
    /// actions and whose agents read the settings it declares.
    pub(crate) schema: Arc<afkd_lang::PluginSchema>,
}

/// A provider whose actions code may call (lang-v2 §16.3), or whose withables it
/// may enter (§15.2): what a child started for one call or one scope needs, beside a
/// trigger child's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActionProvider {
    /// The plugin as its manifest names it, for the sentences about it.
    pub(crate) plugin: String,
    /// Its install name, `@acme/kanban`: what code calls its actions by, and the tag its
    /// child's stderr is logged under.
    pub(crate) install: String,
    /// The program to spawn, resolved against the plugin's directory and never executed
    /// by discovery.
    pub(crate) exec: PathBuf,
    /// The plugin protocol its manifest declares, which the call request carries.
    pub(crate) proto: u32,
    /// Its typed schema, whose actions and withables a call's and a scope's arguments are
    /// bound against.
    pub(crate) schema: Arc<afkd_lang::PluginSchema>,
}

impl PluginKind {
    /// Trigger kind — or, when `worker`, worker kind — `kind` of plugin `name`, read off
    /// its typed `schema`: a `list`-typed key (§13.8's claim keys or §9.1's common agent
    /// keys included) is repeatable, and a hook slot, which is code rather than a
    /// setting, is not a key at all. A config's checker has already typed its block.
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
        PluginKind {
            plugin: name.to_string(),
            kind: kind.to_string(),
            proto: PROTO_V2,
            exec: exec.to_path_buf(),
            repeatable: checked
                .settings
                .keys
                .iter()
                .filter(|key| matches!(key.ty, ValueType::List(_)))
                .map(|key| key.name.clone())
                .collect(),
            schema: Arc::clone(schema),
        }
    }
}

/// One installed plugin as `afkd plugins` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InstalledPlugin {
    /// The path it lives at under the plugins root: `@scope/name`, or a flat `name`.
    pub(crate) name: String,
    pub(crate) version: String,
    /// The plugin protocol its manifest declares.
    pub(crate) proto: u32,
    pub(crate) shape: Shape,
    /// Where it was installed from — a git URL, or a local path.
    pub(crate) source: String,
    /// What it provides, already worded as a config writes it, in declaration order
    /// (`service kanban`, `agent kanban.fast`, `action kanban.move_to`); empty for a shape
    /// that provides none.
    pub(crate) kinds: Vec<String>,
    /// The skills it supplies (ADR-0082 amendment), each the **leaf** name of a directory
    /// under its `skills/` holding a `SKILL.md`, sorted; empty for the common case of a
    /// plugin carrying no `skills/` at all. A config reaches one as `<plugin>/<skill>`,
    /// so the prefix is this plugin's [`name`](Self::name) and the collision-freedom
    /// between two plugins is structural. Every shape may supply skills: a skill is data,
    /// so the shape rules that gate `exec` do not apply.
    pub(crate) skills: Vec<String>,
    /// The program a provider or a companion *is*: the manifest's `exec`, joined onto
    /// [`dir`](Self::dir) and never executed by discovery. `None` **iff** the shape is
    /// [`Shape::ConfPack`], which ships no executable.
    pub(crate) exec: Option<PathBuf>,
    /// The plugin's own directory under the plugins root — where discovery found it, so
    /// it is **carried** rather than re-derived from the environment (the registry's
    /// posture everywhere else). It is the working directory a companion's child runs in;
    /// `exec`'s parent is *not* it, because a manifest may write `exec = "bin/web"`.
    pub(crate) dir: PathBuf,
    /// What a config's checker reads of it.
    pub(crate) schema: afkd_lang::PluginSchema,
    /// The `[[value]]`s its manifest still declares, by name, which are not read: a
    /// plugin exposes no values. Install refuses a plugin that has any
    /// ([`values_refusal`]), and a config load warns that they are ignored
    /// ([`Plugins::ignored_value_manifests`]).
    pub(crate) ignored_values: Vec<String>,
}

/// Every plugin installed under one root, indexed by the kinds they provide.
///
/// The empty value ([`Default`]) is what a registry built from the compiled-in providers
/// alone carries, so `builtin()` can never be steered by what happens to be on the
/// developer's disk.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Plugins {
    installed: Vec<InstalledPlugin>,
    /// The providers' trigger kinds, keyed `<install>.<kind>`.
    triggers: BTreeMap<String, PluginKind>,
    /// The providers' worker kinds, keyed `<install>.<kind>` — `triggers`' twin.
    workers: BTreeMap<String, PluginKind>,
    /// The providers that declare actions or withables, keyed by install name: what a
    /// plugin action outside its service's own trigger child starts a child of.
    actions: BTreeMap<String, ActionProvider>,
}

impl Plugins {
    /// Walk `root` and load every plugin under it, collecting **every** fault rather than
    /// stopping at the first: three broken plugins report three problems, and a good
    /// plugin beside them still loads.
    ///
    /// Pure over the path — no environment, no anchor — so a test drives it over a
    /// tempdir with no process-global state to lock.
    ///
    /// A directory entry is **skipped in silence** when it is not a directory, or when it
    /// holds no [`MANIFEST_FILENAME`] (ADR-0082 §9: an editor backup is not a fault).
    /// Everything past that point is a named
    /// [`ConfigError::PluginManifest`] against the manifest path, and the offending plugin
    /// contributes nothing.
    ///
    /// A directory whose name begins with `@` is a **scope**, never a plugin: the walk
    /// descends exactly one level into it and no further, so `@testplugs/webui` is a
    /// plugin and `@a/b/c` is nothing at all. The name a plugin is loaded under is the
    /// path it lives at under `root`, which is why the expected name is composed here and
    /// passed to [`Plugins::load_one`] rather than derived there.
    ///
    /// Inside a scope the composed name is held to [`is_plugin_name`], so a manifest at
    /// `@a/@b` or `@a/.x` is a named fault rather than a plugin under a name the grammar
    /// refuses. The top level is deliberately **not** held to it: a flat `plugins/.hidden/`
    /// declaring `name = ".hidden"` has always loaded, and tightening that is a separate
    /// question from scoping.
    pub(crate) fn load_from(root: &Path) -> (Self, Vec<ConfigError>) {
        let mut plugins = Plugins::default();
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
                Err(problem) => faults.push(ConfigError::PluginManifest {
                    path: manifest_path,
                    problem,
                }),
            }
        }
        (plugins, faults)
    }

    /// Load the plugins one level inside the scope directory `dir`, whose own name is
    /// `scope`, pushing every fault onto `faults`.
    ///
    /// The scope's own fault, if it has one, is pushed **before** the plugins inside it,
    /// so the fault order stays the path order. A broken plugin in a scope does not stop
    /// the others, on `load_from`'s collect-every-fault terms.
    fn load_scope(&mut self, dir: &Path, scope: &str, faults: &mut Vec<ConfigError>) {
        // The one mistake §9 will *not* pass over in silence: a manifest directly inside a
        // scope is a plugin placed where a scope goes, and the editor-backup rule is about
        // a directory holding **no** manifest at all.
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
            let loaded = if is_plugin_name(&expected) {
                self.load_one(&inner, &manifest_path, &expected)
            } else {
                Err(format!(
                    "lives at `{expected}` under the plugins root, which is not a usable \
                     plugin name: a scope is `@` followed by a name, and holds one level \
                     of directories that may not themselves begin with `@` or a dot"
                ))
            };
            if let Err(problem) = loaded {
                faults.push(ConfigError::PluginManifest {
                    path: manifest_path,
                    problem,
                });
            }
        }
    }

    /// Load the one manifest at `manifest_path`, whose directory is `dir`, into `self` —
    /// or return the one-line problem that refuses it.
    ///
    /// `expected` is the name that directory *is* — its path under the plugins root, which
    /// the caller composes because only the walk knows whether `dir` sits in a scope.
    ///
    /// Past the header's own rules, the typed tables are read by [`manifest_v2::read`]. A
    /// config's checker reaches the kinds through [`Self::lang_schemas`], in the plugin's
    /// own namespace, and a provider's trigger and worker kinds are registered under
    /// `<install>.<kind>` for the lowered service and agent to run — so there is no
    /// cross-plugin kind collision to refuse, and two plugins may share a leaf.
    fn load_one(&mut self, dir: &Path, manifest_path: &Path, expected: &str) -> Result<(), String> {
        let text = std::fs::read_to_string(manifest_path)
            .map_err(|err| format!("could not be read: {err}"))?;
        // `toml`'s own complaint carries the line and column of the offending span, and
        // serde's carries the missing/ill-typed field — both are the whole problem, so
        // neither is re-worded here. Its multi-line "TOML parse error" rendering is folded
        // to one line: a card message is one column of an aligned card.
        let manifest: Manifest = toml::from_str(&text).map_err(|err| one_line(&err.to_string()))?;

        if !speaks(manifest.proto) {
            return Err(unspoken(manifest.proto));
        }
        // The name **is** the path the plugin lives at under the plugins root (ADR-0082
        // §9) — it is what `uninstall` and `update` take — so a mismatch would make the
        // listing and every later verb incoherent about which directory it means. The one
        // latitude is `@local`: an unscoped name lives there (`same_plugin`), and the plugin
        // is known by its path from here on.
        if !same_plugin(expected, &manifest.name) {
            return Err(format!(
                "declares name `{}`, but it lives at `{expected}` under the plugins root",
                manifest.name
            ));
        }
        if manifest.name.trim().is_empty() {
            return Err("declares an empty `name`".to_string());
        }
        // What the shape says about an executable (ADR-0082 §8). A `conf-pack`'s whole
        // payload is config fragments an operator `include`s — no protocol, no executable,
        // nothing to build — so `exec` and `build` are each a contradiction with the shape
        // rather than a harmless extra key, and the other two shapes *are* an executable.
        // The resolved path is `exec` joined onto the plugin's own directory; nothing runs
        // it, this is discovery.
        let exec = match (manifest.shape, manifest.exec.as_deref()) {
            (Shape::ConfPack, Some(_)) => {
                return Err(
                    "declares `exec`, but its shape is `conf-pack`; a conf pack ships \
                     config fragments and no executable"
                        .to_string(),
                )
            }
            (Shape::ConfPack, None) if manifest.build.is_some() => {
                return Err(
                    "declares `build`, but its shape is `conf-pack`; a conf pack ships \
                     config fragments and has nothing to build"
                        .to_string(),
                )
            }
            (Shape::ConfPack, None) => None,
            (shape, None) => {
                return Err(format!(
                    "declares no `exec`; a `{shape}` is an executable, and only a \
                     `conf-pack` ships none"
                ))
            }
            (_, Some(exec)) if exec.trim().is_empty() => {
                return Err("declares an empty `exec`".to_string())
            }
            (_, Some(exec)) => Some(dir.join(exec)),
        };

        let install = install_name(expected);
        let read = manifest_v2::read(&text, &install, manifest.shape)?;
        if let (Shape::Provider, Some(exec)) = (manifest.shape, exec.as_ref()) {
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
                        plugin: expected.to_string(),
                        install: install.clone(),
                        exec: exec.clone(),
                        proto: PROTO_V2,
                        schema,
                    },
                );
            }
        }
        // The skills it supplies (ADR-0082 amendment), read off the **tree**: a skill
        // directory is already self-describing through its `SKILL.md`, so a second
        // declaration in the manifest would be a source of truth that can disagree with
        // it. This sits after every refusal above, which is what makes "a plugin whose
        // manifest is refused supplies no skills" structural rather than a second check.
        let skills = skills_in(&dir.join(SKILLS_SUBDIR));
        self.installed.push(InstalledPlugin {
            name: expected.to_string(),
            version: manifest.version,
            proto: manifest.proto,
            shape: manifest.shape,
            source: manifest.source.into_inner(),
            kinds: read.listing,
            skills,
            exec,
            dir: dir.to_path_buf(),
            schema: read.schema,
            ignored_values: read.ignored_values,
        });
        Ok(())
    }

    /// The plugin-provided trigger kind `kind`, spelled `<install>.<kind>`, if one
    /// provides it.
    pub(crate) fn trigger(&self, kind: &str) -> Option<&PluginKind> {
        self.triggers.get(kind)
    }

    /// The plugin-provided worker kind `kind`, spelled `<install>.<kind>`, if one provides
    /// it.
    pub(crate) fn worker(&self, kind: &str) -> Option<&PluginKind> {
        self.workers.get(kind)
    }

    /// Every provider that declares actions or withables, keyed by install name — the
    /// table the per-call adapter is built over.
    pub(crate) fn action_providers(&self) -> &BTreeMap<String, ActionProvider> {
        &self.actions
    }

    /// The installed plugins, in discovery (sorted-directory) order.
    pub(crate) fn installed(&self) -> &[InstalledPlugin] {
        &self.installed
    }

    /// The installed plugin a config names `install`, if one is — by its install name as
    /// [`Self::lang_installed`] gives it, so a flat `webui/` answers to `@local/webui`. The
    /// inverse of `lang_installed`, and the lookup every plugin name goes through.
    pub(crate) fn installed_by_install_name(&self, install: &str) -> Option<&InstalledPlugin> {
        self.installed
            .iter()
            .find(|p| install_name(&p.name) == install)
    }

    /// Each installed plugin's name paired with the `skills` directory it supplies
    /// (ADR-0082 amendment) — the plugin tier the skill wiring hands to the engine. One
    /// entry per plugin, whether or not it carries skills: a plugin with none contributes
    /// a directory that simply never exists, exactly as an absent user tier does.
    pub(crate) fn skill_roots(&self) -> Vec<(String, PathBuf)> {
        self.installed
            .iter()
            .map(|p| (p.name.clone(), p.dir.join(SKILLS_SUBDIR)))
            .collect()
    }

    /// Every `<plugin>/<skill>` name the installed plugins supply, in discovery order —
    /// the set `validate` suppresses its unbundled-skill note over. **Exact**: a plugin
    /// that carries no skills contributes nothing, so a typo in either half of a name
    /// still warns.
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

    /// Every installed plugin as config language v2 names it (ADR-0083): its scoped
    /// install name, a flat one read as `@local/<name>`, its directory and its shape.
    /// The list a v2 config's plugin imports resolve against.
    pub(crate) fn lang_installed(&self) -> Vec<afkd_lang::InstalledPlugin> {
        self.installed
            .iter()
            .map(|p| afkd_lang::InstalledPlugin {
                name: install_name(&p.name),
                dir: p.dir.clone(),
                shape: match p.shape {
                    Shape::Provider => afkd_lang::PluginShape::Provider,
                    Shape::Companion => afkd_lang::PluginShape::Companion,
                    Shape::ConfPack => afkd_lang::PluginShape::ConfPack,
                },
            })
            .collect()
    }

    /// The schema of every installed plugin, keyed by its install name as
    /// [`Self::lang_installed`] gives it: what a config's checker reads.
    pub(crate) fn lang_schemas(&self) -> BTreeMap<String, afkd_lang::PluginSchema> {
        self.installed
            .iter()
            .map(|p| (install_name(&p.name), p.schema.clone()))
            .collect()
    }

    /// Each installed plugin whose manifest still declares `[[value]]`s, which are not read:
    /// its manifest's path, its install name and the values' names, in discovery order.
    /// What a v2 config load warns about.
    pub(crate) fn ignored_value_manifests(&self) -> Vec<(PathBuf, String, Vec<String>)> {
        self.installed
            .iter()
            .filter(|p| !p.ignored_values.is_empty())
            .map(|p| {
                (
                    p.dir.join(MANIFEST_FILENAME),
                    install_name(&p.name),
                    p.ignored_values.clone(),
                )
            })
            .collect()
    }

    /// Whether nothing is installed — true for the empty value every `builtin()` registry
    /// carries.
    pub(crate) fn is_empty(&self) -> bool {
        self.installed.is_empty()
    }

    /// Load the plugins installed under **this host's** config directory. The one place
    /// this module reads an anchor, reached only from the registry's discovery
    /// constructors; an unresolvable anchor is "nothing installed", like an absent root.
    pub(crate) fn discover() -> (Self, Vec<ConfigError>) {
        match crate::paths::plugins_dir() {
            Some(root) => Plugins::load_from(&root),
            None => (Plugins::default(), Vec::new()),
        }
    }
}

/// The manifest facts the **install verbs** read, lifted off one parse (ADR-0082 §10).
///
/// Discovery answers "does this placed plugin resolve?"; install answers "what is this
/// staged tree, and where do I put it?" — two questions over the same file, so they share
/// the one [`Manifest`] parser rather than growing a second schema that could drift from
/// it. Everything here is the manifest **as written**: nothing is joined onto a directory
/// and no typed table is read, because at peek time the tree is still in staging under
/// whatever name the fetch produced.
#[derive(Debug)]
pub(crate) struct ManifestFacts {
    /// The plugin's name as the manifest declares it; [`install_name`] is the directory it
    /// is placed under.
    pub(crate) name: String,
    /// The version `update` compares to decide whether there is anything to advance.
    pub(crate) version: String,
    /// What the plugin is — a `companion` is what the daemon runs alongside itself, a
    /// `provider` supplies kinds and actions, and a `conf-pack` is config fragments with no
    /// process at all.
    pub(crate) shape: Shape,
    /// The program, relative to the plugin's own directory — `None` for a `conf-pack`,
    /// whose payload is config fragments. Carried as the manifest writes it: whether the
    /// value **agrees with the shape** is [`Plugins::load_from`]'s rule, run over the
    /// staged tree, exactly as the name and kind checks are.
    pub(crate) exec: Option<String>,
    /// The command line that builds `exec` from source, if the author declared one. A
    /// plugin that declares none is installed with no toolchain present.
    pub(crate) build: Option<String>,
    /// The byte range of the `source` value in the manifest text, **quotes included** —
    /// what [`crate::install`] overwrites to record the source it actually resolved.
    pub(crate) source_span: std::ops::Range<usize>,
}

/// Read the manifest at `path` for the install verbs, or return the one-line problem that
/// refuses it — the same wording [`Plugins::load_from`] reports a broken manifest with, so
/// an operator meets one vocabulary whether the plugin is being placed or already is.
///
/// Only the manifest's **own** coherence is judged here (it parses, and it speaks this
/// build's protocol). Everything that needs the tree in its final shape — the name/directory
/// agreement, the typed tables and their cross-checks — is [`Plugins::load_from`]'s,
/// which install runs over the staged tree before placing it.
pub(crate) fn manifest_facts(path: &Path) -> Result<ManifestFacts, String> {
    let text = std::fs::read_to_string(path).map_err(|err| format!("could not be read: {err}"))?;
    let manifest: Manifest = toml::from_str(&text).map_err(|err| one_line(&err.to_string()))?;
    if !speaks(manifest.proto) {
        return Err(unspoken(manifest.proto));
    }
    // The name **is** the path the plugin lives at under the plugins root (ADR-0082 §9),
    // and install is the one reader that meets it before any directory exists — so it is
    // the one that has to refuse a name no tree there could spell. `load_from` gets this
    // for free from its name-equals-path check, over the same predicate: install places
    // what discovery loads, scoped or flat.
    if !is_plugin_name(&manifest.name) {
        return Err(format!(
            "declares name `{}`, which cannot be a plugin's path under the plugins root: \
             a name is one directory segment, or an `@scope/leaf` pair of them, so it may \
             not be empty, `.` or `..`, begin with a dot, or hold a `/` outside a scope",
            manifest.name
        ));
    }
    Ok(ManifestFacts {
        name: manifest.name,
        version: manifest.version,
        shape: manifest.shape,
        exec: manifest.exec,
        build: manifest.build,
        source_span: manifest.source.span(),
    })
}

/// The scope an unscoped plugin is installed under (lang-v2 §16.2).
const LOCAL_SCOPE: &str = "@local";

/// Why install and update refuse a manifest that declares the `[[value]]`s `names`: a
/// plugin exposes no values (lang-v2 §16.3), so "myself" is a parameter's default or an
/// action of its own.
pub(crate) fn values_refusal(names: &[String]) -> String {
    format!(
        "declares `[[value]]` {}, but plugins expose no values; give \"myself\" as an \
         action parameter's `default`, or as an action that takes no argument",
        value_names(names)
    )
}

/// The `[[value]]` names `names` as a sentence shows them: `` `me`, `bot` ``.
pub(crate) fn value_names(names: &[String]) -> String {
    let names: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
    names.join(", ")
}

/// The name a plugin whose manifest declares `name` is installed under: a scoped name as it
/// is, and an unscoped one in the [`LOCAL_SCOPE`], `inbox` as `@local/inbox`.
pub(crate) fn install_name(name: &str) -> String {
    match name.starts_with('@') {
        true => name.to_string(),
        false => format!("{LOCAL_SCOPE}/{name}"),
    }
}

/// Whether a manifest declaring `manifest_name` may live at `installed` under the plugins
/// root: at its own name, or at its [`install_name`]. The one predicate discovery and
/// `update` both hold a manifest to, so they cannot disagree about which directory a
/// manifest may live in — a flat `x` keeps loading and updating where it is.
pub(crate) fn same_plugin(installed: &str, manifest_name: &str) -> bool {
    manifest_name == installed || install_name(manifest_name) == installed
}

/// Whether `name` is a usable plugin name: one directory segment, or a scoped
/// `@scope/leaf` pair of them (ADR-0082 §9). The name **is** the path the plugin lives at
/// under the plugins root, so the grammar is exactly what a one- or two-level tree there
/// can spell.
///
/// [`str::split_once`] takes the **first** `/`, so `@a/b/c` leaves `b/c` as the leaf and
/// [`is_directory_name`] refuses it for the separator: three levels never parse.
pub(crate) fn is_plugin_name(name: &str) -> bool {
    match name.split_once('/') {
        // A bare `@word` is a scope with no plugin in it, not a plugin called `@word`.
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

/// Whether `name` is usable as one directory name — one segment of the path a plugin
/// lives at under the plugins root. The per-segment rule behind [`is_plugin_name`], which
/// is the whole-name one.
fn is_directory_name(name: &str) -> bool {
    !name.is_empty()
        && name == name.trim()
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\0')
}

/// The directories directly under `dir`, **sorted** — so two hosts with the same plugins
/// installed report the same faults in the same order and the listing is stable. Both
/// levels of the walk read through this — and so does [`skills_in`] — so a scope's plugins
/// and a plugin's skills are ordered on the same terms the plugins root is.
///
/// An absent (or unreadable) directory is "nothing installed": the tier is opt-in and
/// nothing creates it, exactly as the user skills tier is skipped while absent.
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

/// The skills a plugin supplies from its `skills` directory (ADR-0082 amendment): the
/// leaf name of every direct child holding a `SKILL.md`, sorted by [`sorted_dirs`].
///
/// The layout is **flat** — one level, `skills/<name>/SKILL.md` — which is exactly what
/// this enumerates. A child without a `SKILL.md` is skipped **in silence**, ADR-0082 §9's
/// editor-backup rule unchanged: a directory that is not a skill is not a fault. An absent
/// `skills` directory is the common case and yields nothing, the way an absent user skills
/// tier is simply skipped.
fn skills_in(dir: &Path) -> Vec<String> {
    sorted_dirs(dir)
        .iter()
        .filter(|skill| skill.join(SKILL_MANIFEST_FILENAME).is_file())
        .map(|skill| file_name_of(skill))
        .collect()
}

/// The final component of `path` — one segment of the name a plugin is loaded under.
fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Fold a multi-line complaint onto one line, so it fits the single-line column contract
/// every `card_message` honours. `toml`'s parse errors are three lines (the message, the
/// offending span, and a caret rule); the span rule is dropped and the rest joined.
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

/// What `afkd plugins` prints: the listing lines for stdout, and one named fault per
/// broken manifest for stderr.
///
/// Rendering-agnostic, like [`RunsReport`](crate::RunsReport): the app composes the lines
/// and the CLI owns the terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginsReport {
    /// The lines to print, header first.
    pub lines: Vec<String>,
    /// One `<manifest path>: <problem>` per fault, in discovery order. A non-empty list is
    /// exit 1: a broken manifest is never a silent skip.
    pub faults: Vec<String>,
}

/// The column headers of the listing, in order.
const HEADERS: [&str; 5] = ["NAME", "VERSION", "SHAPE", "SUPPLIES", "SOURCE"];

/// The blank columns between two cells, matching `afkd runs`'s table.
const GUTTER: usize = 2;

/// What a plugin that supplies neither a kind nor a skill prints in the `SUPPLIES`
/// column. The column is no longer the provider-only `KINDS` it once was: a skill is
/// data, so a companion and a conf-pack fill it too (ADR-0082 amendment).
const NO_SUPPLIES: &str = "—";

/// What one plugin supplies, as the `SUPPLIES` cell reads it: its kinds already worded,
/// in declaration order, then `skill <name>` per skill it carries, in discovery order,
/// joined with `", "`. [`NO_SUPPLIES`] prints only when it supplies nothing at all.
fn supplies(row: &InstalledPlugin) -> String {
    let cells: Vec<String> = row
        .kinds
        .iter()
        .cloned()
        .chain(row.skills.iter().map(|skill| format!("skill {skill}")))
        .collect();
    match cells.is_empty() {
        true => NO_SUPPLIES.to_string(),
        false => cells.join(", "),
    }
}

/// Compose the `afkd plugins` listing from what is installed under one root. Split from
/// [`crate::installed_plugins`] so a test renders realistic rows without an anchor.
///
/// Column widths are measured from the rows in terminal **cells** (`unicode-width`), the
/// same rule `afkd runs` follows, so a CJK or emoji-bearing plugin name does not shear
/// every column to its right.
pub(crate) fn render_plugins(plugins: &Plugins, faults: &[ConfigError]) -> PluginsReport {
    let mut lines = Vec::with_capacity(plugins.installed().len() + 2);
    lines.push(match plugins.is_empty() {
        true => "afkd: no plugins installed".to_string(),
        false => format!(
            "afkd: {} plugin{} installed",
            plugins.installed().len(),
            match plugins.installed().len() {
                1 => "",
                _ => "s",
            }
        ),
    });

    let table: Vec<[String; 5]> = plugins
        .installed()
        .iter()
        .map(|row| {
            [
                row.name.clone(),
                row.version.clone(),
                row.shape.to_string(),
                supplies(row),
                row.source.clone(),
            ]
        })
        .collect();
    if !table.is_empty() {
        let mut widths = HEADERS.map(UnicodeWidthStr::width);
        for row in &table {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = (*width).max(cell.width());
            }
        }
        lines.push(padded(&HEADERS.map(String::from), &widths));
        lines.extend(table.iter().map(|row| padded(row, &widths)));
    }

    PluginsReport {
        lines,
        faults: faults.iter().map(fault_line).collect(),
    }
}

/// One fault as `afkd plugins` reports it: the manifest path, then the problem. The CLI
/// prefixes its own `afkd plugins: `, so this is the part that names *what* is wrong.
///
/// Every fault discovery raises is a [`ConfigError::PluginManifest`]; the `_` arm exists
/// only because the type is open, and falls back to the fault's own one-liner.
fn fault_line(error: &ConfigError) -> String {
    match error {
        ConfigError::PluginManifest { path, problem } => {
            format!("{}: {problem}", path.display())
        }
        other => other.to_string(),
    }
}

/// The `afkd plugins` backend: discover what is installed under this host's config
/// directory and compose its listing (ADR-0082).
///
/// Purely local — it contacts no daemon and spawns nothing, so it is named like
/// [`unpack_skills`](crate::unpack_skills) rather than the `query_*` family (a `query_*`
/// in this crate means "speak to a daemon over the control socket"). An absent root is
/// zero rows and zero faults, which the CLI reports as exit 0.
pub fn installed_plugins() -> PluginsReport {
    let (plugins, faults) = crate::factories::ProviderRegistry::discover_plugins();
    render_plugins(&plugins, &faults)
}

/// Join `cells` into one line, each padded to its column's width plus the gutter. The last
/// column is written bare, so no line carries trailing blanks.
fn padded(cells: &[String; 5], widths: &[usize; 5]) -> String {
    let mut line = String::new();
    for (index, cell) in cells.iter().enumerate() {
        line.push_str(cell);
        if index + 1 < cells.len() {
            line.push_str(&" ".repeat(widths[index].saturating_sub(cell.width()) + GUTTER));
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plant `<root>/<dir>/afkd-plugin.toml` with `body`. `dir` is the directory name, so a
    /// test can deliberately make it disagree with the manifest's `name`.
    fn plant(root: &Path, dir: &str, body: &str) {
        let home = root.join(dir);
        std::fs::create_dir_all(&home).expect("plugin dir");
        std::fs::write(home.join(MANIFEST_FILENAME), body).expect("manifest");
    }

    /// Plant one skill inside the plugin at `<root>/<dir>`: `skills/<skill>/SKILL.md` with
    /// `body` as its text, the layout a plugin supplies skills through (ADR-0082
    /// amendment).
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

    /// A realistic provider manifest: a forge-shaped main trigger with two required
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
build = "cargo build --release"

[[kind]]
name = "linear"
role = "trigger"
main = true

  [[kind.setting]]
  name = "api_key"
  type = "string"
  required = true

  [[kind.setting]]
  name = "team"
  type = "string"
  required = true

  [[kind.setting]]
  name = "label"
  type = "list[string]"

  [[kind.setting]]
  name = "poll_interval"
  type = "duration"

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" } ]

[[kind]]
name = "bot"
role = "worker"

  [[kind.setting]]
  name = "model"
  type = "string"

  [[kind.setting]]
  name = "think_time"
  type = "duration"
"#
        .to_string()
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
  type = "list[string]"
"#
        .trim_start()
        .to_string()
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
            &crate::manifest_v2::kanban_fixture("@acme/kanban"),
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
        assert!(kanban.ignored_values.is_empty());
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
    fn a_directory_with_no_manifest_is_skipped_silently() {
        // An editor backup, a stray checkout, a plain file: none is a plugin, and none is
        // a fault (ADR-0082 §9).
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join("linear.bak")).expect("dir");
        std::fs::write(tmp.path().join("README.md"), "not a plugin").expect("file");
        plant(tmp.path(), "linear", &linear_manifest());
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        assert_eq!(plugins.installed().len(), 1);
    }

    #[test]
    fn an_absent_plugins_root_is_no_plugins_and_no_faults() {
        // The tier is opt-in and nothing creates it, so its absence is silence.
        let tmp = tempfile::tempdir().expect("tempdir");
        let (plugins, faults) = load(&tmp.path().join("never-created"));
        assert!(plugins.is_empty());
        assert!(faults.is_empty(), "{faults:?}");
    }

    #[test]
    fn an_unparseable_manifest_is_a_named_fault() {
        // The parser's own complaint is the problem — it carries the offending line and
        // column, which afkd could not word better — folded onto one line for the card.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "linear",
            "name = \"linear\"\nversion = 0.3.1 broken\n",
        );
        let (plugins, faults) = load(tmp.path());
        assert!(plugins.is_empty(), "a broken manifest contributes nothing");
        let problem = one_problem(&faults);
        assert!(
            !problem.contains('\n'),
            "the card body is one line, got: {problem}"
        );
        assert!(
            problem.to_lowercase().contains("parse"),
            "the parser's own complaint reaches the operator, got: {problem}"
        );
        let ConfigError::PluginManifest { path, .. } = &faults[0] else {
            unreachable!()
        };
        assert_eq!(path, &tmp.path().join("linear").join(MANIFEST_FILENAME));
    }

    #[test]
    fn a_manifest_missing_a_field_is_a_named_fault() {
        // serde's own message names the field; nothing is guessed or defaulted. `version`
        // rather than `exec`, which is required for two shapes out of three and so is a
        // rule `load_one` states rather than one the schema can (see the conf-pack tests).
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "linear",
            "name = \"linear\"\nproto = 2\nshape = \"provider\"\nsource = \"/src\"\n\
             exec = \"afkd-linear\"\n",
        );
        let (_plugins, faults) = load(tmp.path());
        assert!(
            one_problem(&faults).contains("version"),
            "the missing field is named: {:?}",
            faults[0]
        );
    }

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
             [[config.setting]]\nname = \"allow\"\ntype = \"list[string]\"\n\
             [[config.setting]]\nname = \"refresh\"\ntype = \"duration\"\ndefault = \"1m\"\n\
             [[config.setting]]\nname = \"title\"\ntype = \"string\"\ndefault = \"監視 — afkd\"\n",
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
        // Where `afkd install` puts an unscoped plugin: the manifest keeps its bare name.
        plant(
            tmp.path(),
            "@local/kanban",
            &crate::manifest_v2::kanban_fixture("kanban"),
        );
        // A flat plugin placed before `@local` existed.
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
    fn a_flat_manifest_naming_itself_under_local_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "kanban",
            &crate::manifest_v2::kanban_fixture("@local/kanban"),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(plugins.is_empty());
        assert_eq!(
            one_problem(&faults),
            "declares name `@local/kanban`, but it lives at `kanban` under the plugins root"
        );
    }

    #[test]
    fn two_proto_2_plugins_may_share_a_leaf_and_their_kind_names() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for name in ["@acme/kanban", "@other/kanban"] {
            plant(tmp.path(), name, &crate::manifest_v2::kanban_fixture(name));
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

    /// A proto 1 manifest — untyped `[[trigger]]` lists, a nested `[[trigger.block]]`
    /// lifecycle vocabulary, a `[[command]]` and a companion-style `[config]` list — is
    /// refused at discovery with one sentence naming manifest v2, and so is any other
    /// protocol this build does not speak. Both integers are named, so an operator can
    /// tell "upgrade afkd" from "upgrade the plugin".
    #[test]
    fn a_proto_1_manifest_is_refused_naming_manifest_v2() {
        let proto_1 = r#"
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
        for (manifest, proto) in [
            (proto_1.to_string(), 1),
            (linear_manifest().replace("proto = 2", "proto = 3"), 3),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            plant(tmp.path(), "linear", &manifest);
            plant_skill(tmp.path(), "linear", "triage", &skill_body("triage"));
            let (plugins, faults) = load(tmp.path());
            assert_eq!(
                one_problem(&faults),
                format!(
                    "declares plugin protocol {proto}; this afkd requires manifest v2 \
                     (proto = 2)"
                )
            );
            assert_eq!(
                fault_path(&faults[0]),
                tmp.path().join("linear").join(MANIFEST_FILENAME)
            );
            assert!(plugins.is_empty(), "proto {proto}: {:?}", names(&plugins));
            assert!(
                plugins.trigger("linear").is_none()
                    && plugins.trigger("@local/linear.linear").is_none(),
                "proto {proto}: no kind is provided"
            );
        }
    }

    #[test]
    fn a_name_that_is_not_the_directory_name_is_refused() {
        // The name IS the path it lives at — it is what `uninstall`/`update` take — so a
        // mismatch would make the listing and every later verb incoherent.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "linear-trigger", &linear_manifest());
        let (plugins, faults) = load(tmp.path());
        assert!(plugins.is_empty());
        assert_eq!(
            one_problem(&faults),
            "declares name `linear`, but it lives at `linear-trigger` under the plugins root"
        );
    }

    #[test]
    fn is_plugin_name_accepts_a_bare_and_a_scoped_name() {
        // The whole grammar a one- or two-level tree under the plugins root can spell —
        // including a non-ASCII name, which is a directory name like any other.
        for name in [
            "webui",
            "linear-bot",
            "媒体",
            "@testplugs/webui",
            "@a/b",
            "@testplugs/媒体",
        ] {
            assert!(is_plugin_name(name), "{name:?} is a usable plugin name");
        }
    }

    #[test]
    fn is_plugin_name_refuses_every_other_shape() {
        // A bare `@word` is a **scope**, not a plugin, so it is refused here even though
        // it is a perfectly good directory name — that is the narrowing this grammar
        // buys, and a scope holds plugins rather than being one.
        for name in [
            "@",
            "@a/",
            "/x",
            "a/b",
            "@a/b/c",
            "@a/.x",
            "@a/@b",
            "@foo",
            "we\0bui",
            "@testplugs/we\0bui",
            " webui",
            "webui ",
            "",
            ".",
            "..",
            ".hidden",
        ] {
            assert!(
                !is_plugin_name(name),
                "{name:?} is not a usable plugin name"
            );
        }
    }

    #[test]
    fn a_scoped_plugin_is_discovered_under_its_scoped_name() {
        // The card's whole point: a tree hand-placed one level inside a `@` directory is a
        // plugin, named exactly the path it lives at, with every field it declares intact.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "@testplugs/linear",
            &linear_manifest().replacen("name = \"linear\"", "name = \"@testplugs/linear\"", 1),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");

        let installed = plugins
            .installed_by_install_name("@testplugs/linear")
            .expect("the scoped name resolves");
        assert_eq!(installed.version, "0.3.1");
        assert_eq!(installed.shape, Shape::Provider);
        assert_eq!(installed.dir, tmp.path().join("@testplugs").join("linear"));
        // Its kinds are registered under its scoped install name.
        let trigger = plugins
            .trigger("@testplugs/linear.linear")
            .expect("the kind resolves");
        assert_eq!(trigger.plugin, "@testplugs/linear");
        assert_eq!(trigger.repeatable, ["label"]);
        assert!(plugins.trigger("@local/linear.linear").is_none());
    }

    #[test]
    fn a_scoped_name_that_disagrees_with_its_path_is_refused() {
        // The flat mismatch one level down, and the sentence has to name **both** — the
        // name declared and the path it actually sits at, scope included.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "@testplugs/webui",
            &companion_manifest().replace("name = \"webui\"", "name = \"@other/webui\""),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(plugins.is_empty());
        assert_eq!(
            one_problem(&faults),
            "declares name `@other/webui`, but it lives at `@testplugs/webui` under the \
             plugins root"
        );
    }

    #[test]
    fn a_manifest_directly_inside_a_scope_is_a_named_fault() {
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

    #[test]
    fn a_scope_holding_an_unusable_directory_is_a_named_fault() {
        // The walk refuses exactly what the grammar refuses: each of these would otherwise
        // satisfy the name-equals-path check and load under a name nothing may spell — a
        // second `@`, a dot-leader, and a scope that is nothing but its own sigil.
        for path in ["@testplugs/@webui", "@testplugs/.webui", "@/webui"] {
            let tmp = tempfile::tempdir().expect("tempdir");
            plant(
                tmp.path(),
                path,
                &companion_manifest().replace("name = \"webui\"", &format!("name = \"{path}\"")),
            );
            let (plugins, faults) = load(tmp.path());
            assert!(plugins.is_empty(), "{path}: {:?}", names(&plugins));
            assert_eq!(
                one_problem(&faults),
                format!(
                    "lives at `{path}` under the plugins root, which is not a usable \
                     plugin name: a scope is `@` followed by a name, and holds one level \
                     of directories that may not themselves begin with `@` or a dot"
                ),
                "{path}"
            );
        }
    }

    #[test]
    fn an_empty_scope_a_pluginless_scope_and_a_third_level_are_all_silent() {
        // §9's editor-backup rule, one level down — and the bound: exactly two levels, so
        // a manifest three deep is not a plugin and not a fault either.
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join("@empty")).expect("empty scope");
        std::fs::create_dir_all(tmp.path().join("@testplugs").join("webui.bak"))
            .expect("a manifest-less directory in a scope");
        plant(tmp.path(), "@a/b/c", &companion_manifest());
        let (plugins, faults) = load(tmp.path());
        assert!(plugins.is_empty(), "{:?}", names(&plugins));
        assert!(faults.is_empty(), "{faults:?}");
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
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                other => panic!("unexpected fault: {other:?}"),
            })
            .collect();
        assert_eq!(paths, ["aa_broken", "bb_skewed", "cc_reserved"]);
        assert!(
            faults[2].to_string().contains("`work_dir`"),
            "the third is refused for its table: {}",
            faults[2]
        );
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
    fn a_companion_manifest_contributes_no_kinds_but_is_listed() {
        // The other two shapes provide no kinds: listed, and contributing nothing to the
        // registry — a companion is run by the daemon, not resolved through a config kind.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "webui", &companion_manifest());
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        let webui = &plugins.installed()[0];
        assert_eq!(webui.shape, Shape::Companion);
        assert_eq!(webui.shape.to_string(), "companion");
        assert!(webui.kinds.is_empty());
        assert!(webui.schema.triggers.is_empty() && webui.schema.workers.is_empty());
    }

    /// ADR-0069: the retired `front-end` spelling is **refused**, not aliased — the same
    /// unknown-variant load fault any other misspelling gets, naming all three legal ones.
    #[test]
    fn the_retired_front_end_spelling_is_refused_naming_the_legal_ones() {
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "webui",
            &companion_manifest().replace("shape = \"companion\"", "shape = \"front-end\""),
        );
        let (plugins, faults) = load(tmp.path());
        let problem = one_problem(&faults);
        for legal in ["provider", "companion", "conf-pack"] {
            assert!(problem.contains(legal), "`{legal}` unnamed in: {problem}");
        }
        // Not aliased: the plugin contributes nothing and is not listed.
        assert!(plugins.is_empty(), "the old word must not load");
        // …and the control, so the refusal is about the word and not about the fixture:
        // the same manifest under the new word loads.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "webui", &companion_manifest());
        assert!(load(tmp.path()).1.is_empty());
    }

    /// `exec` is `Some` **iff** the shape ships an executable, across all three shapes —
    /// and a companion with no `[config]` table has no config schema, so its `hello`
    /// settings are `{}`.
    #[test]
    fn exec_is_some_iff_the_shape_ships_an_executable() {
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
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        assert_eq!(plugins.installed().len(), 3);
        for installed in plugins.installed() {
            assert_eq!(
                installed.exec.is_some(),
                installed.shape != Shape::ConfPack,
                "`exec` is Some iff the shape is not a conf pack: {installed:?}"
            );
        }
        let webui = plugins
            .installed_by_install_name("@local/webui")
            .expect("the table-less companion loads");
        assert_eq!(webui.exec.as_ref(), Some(&tmp.path().join("webui/webui")));
        assert!(webui.schema.config.is_none(), "{:?}", webui.schema.config);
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
        assert!(skills_of("plain").is_empty());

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
                    "@testplugs/webui".to_string(),
                    tmp.path().join("@testplugs/webui/skills")
                ),
                ("linear".to_string(), tmp.path().join("linear/skills")),
                ("plain".to_string(), tmp.path().join("plain/skills")),
                ("recipes".to_string(), tmp.path().join("recipes/skills")),
                ("webui".to_string(), tmp.path().join("webui/skills")),
            ]
        );
    }

    #[test]
    fn a_child_of_skills_with_no_manifest_is_neither_listed_nor_a_fault() {
        // ADR-0082 §9's editor-backup rule, unchanged one level down: a directory that is
        // not a skill is not a fault, and neither is a stray file.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "linear", &linear_manifest());
        plant_skill(tmp.path(), "linear", "triage", &skill_body("triage"));
        std::fs::create_dir_all(tmp.path().join("linear/skills/triage.bak")).expect("backup dir");
        std::fs::write(tmp.path().join("linear/skills/notes.txt"), "scratch\n").expect("stray");
        // A nested `SKILL.md` one level too deep: the layout is flat, so it is not a skill.
        std::fs::create_dir_all(tmp.path().join("linear/skills/deep/inner")).expect("deep dir");
        std::fs::write(
            tmp.path().join("linear/skills/deep/inner/SKILL.md"),
            skill_body("inner"),
        )
        .expect("deep SKILL.md");

        let (plugins, faults) = load(tmp.path());
        assert!(
            faults.is_empty(),
            "a non-skill directory is not a fault: {faults:?}"
        );
        assert_eq!(
            plugins
                .installed_by_install_name("@local/linear")
                .expect("linear resolves")
                .skills,
            ["triage"]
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

    /// A realistic **conf-pack** manifest: no `exec`, no `build`, no kinds — the whole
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
        .to_string()
    }

    #[test]
    fn a_conf_pack_manifest_loads_with_no_exec_and_no_kinds() {
        // The shape's whole point: fragments, and nothing afkd would ever spawn. It is
        // listed — so an operator can see what is installed — and contributes no kind to
        // either vocabulary.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "notes", &notes_pack_manifest());
        // The fragments a pack actually ships, beside the manifest: they are data, and
        // discovery neither reads nor validates them.
        std::fs::write(
            tmp.path().join("notes").join("20_services.afkd"),
            "import \"core\"; import \"core:manual\"\n\nminutes :: service(manual) {\n  description \"会議ノート\"\n\n  \
             on_run(run: core.Run) {\n    $ true\n  }\n}\n",
        )
        .expect("fragment");

        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        let installed = &plugins.installed()[0];
        assert_eq!(installed.shape, Shape::ConfPack);
        assert_eq!(installed.version, "1.2.0");
        assert!(installed.kinds.is_empty(), "{:?}", installed.kinds);
        assert_eq!(installed.exec, None);
    }

    #[test]
    fn a_conf_pack_that_declares_an_executable_or_a_build_is_refused() {
        // A conf pack ships config fragments and nothing else (ADR-0082 §8): an `exec` is
        // a protocol it does not speak, and a `build` is a stranger's command line run for
        // a payload that is pure data — which is the one thing this shape exists to avoid.
        // Both name the contradiction, shape included.
        for (line, want) in [
            (
                "exec = \"afkd-notes\"",
                "declares `exec`, but its shape is `conf-pack`; a conf pack ships \
                 config fragments and no executable",
            ),
            (
                "build = \"cargo build --release\"",
                "declares `build`, but its shape is `conf-pack`; a conf pack ships \
                 config fragments and has nothing to build",
            ),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            plant(
                tmp.path(),
                "notes",
                &format!("{}{line}\n", notes_pack_manifest()),
            );
            let (plugins, faults) = load(tmp.path());
            assert!(plugins.is_empty(), "{line}: the manifest must not load");
            assert_eq!(one_problem(&faults), want);
        }
    }

    #[test]
    fn a_conf_pack_that_declares_kinds_is_refused() {
        // The shape/kinds rule, reached for the third shape now that a manifest with no
        // `exec` parses at all.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "notes",
            &format!(
                "{}\n[[kind]]\nname = \"notes\"\nrole = \"trigger\"\n",
                notes_pack_manifest()
            ),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(plugins.is_empty(), "the manifest must not load");
        assert_eq!(
            one_problem(&faults),
            "declares kinds, actions, withables or handle types, but its shape is \
             `conf-pack`; only a `provider` provides them"
        );
        assert!(
            plugins.trigger("@local/notes.notes").is_none(),
            "the refused kind must not reach the registry"
        );
    }

    #[test]
    fn a_provider_or_companion_with_no_exec_is_refused() {
        // The other half of relaxing the schema: `exec` is shape-conditional, not
        // optional, so the two shapes that ARE an executable must still be refused without
        // one — and by afkd's own sentence, since serde no longer complains for them.
        for (shape, dir) in [("provider", "linear"), ("companion", "webui")] {
            let tmp = tempfile::tempdir().expect("tempdir");
            plant(
                tmp.path(),
                dir,
                &format!(
                    "name = \"{dir}\"\nversion = \"1.0.0\"\nproto = 2\nshape = \"{shape}\"\n\
                     source = \"/home/u/src/afkd-{dir}\"\n"
                ),
            );
            let (plugins, faults) = load(tmp.path());
            assert!(plugins.is_empty(), "{shape}: the manifest must not load");
            assert_eq!(
                one_problem(&faults),
                format!(
                    "declares no `exec`; a `{shape}` is an executable, and only a \
                     `conf-pack` ships none"
                )
            );
        }

        // The empty spelling is still its own sentence — a blank `exec` is a typo, not an
        // absent field, and saying "declares no `exec`" for it would misdescribe the file.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "linear",
            &linear_manifest().replace("exec = \"afkd-linear\"", "exec = \"   \""),
        );
        assert_eq!(one_problem(&load(tmp.path()).1), "declares an empty `exec`");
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
        // the shape that proves the column is no longer provider-only.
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
        assert!(report.faults.is_empty());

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
        // The header names what the column now holds, since a skill is not a kind.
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
    fn nothing_installed_renders_one_line() {
        // A header and no table at all — never an empty
        // header row an operator would read as a broken listing.
        let tmp = tempfile::tempdir().expect("tempdir");
        let (plugins, faults) = load(tmp.path());
        let report = render_plugins(&plugins, &faults);
        assert_eq!(report.lines, vec!["afkd: no plugins installed".to_string()]);
        assert!(report.faults.is_empty());
    }

    #[test]
    fn a_broken_manifest_reaches_the_listings_faults() {
        // "Never a silent skip", at the verb: the fault names the manifest path and the
        // problem, which is what the CLI prints to stderr before exiting 1.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "linear", &linear_manifest());
        plant(
            tmp.path(),
            "zed",
            &linear_manifest()
                .replacen("name = \"linear\"", "name = \"zed\"", 1)
                .replace("proto = 2", "proto = 7"),
        );
        let (plugins, faults) = load(tmp.path());
        let report = render_plugins(&plugins, &faults);
        assert_eq!(report.lines[0], "afkd: 1 plugin installed");
        assert_eq!(
            report.faults,
            vec![format!(
                "{}: declares plugin protocol 7; this afkd requires manifest v2 (proto = 2)",
                tmp.path().join("zed").join(MANIFEST_FILENAME).display()
            )]
        );
    }
}
