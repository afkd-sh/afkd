//! The installed-plugin tier (ADR-0082): what is under `<config dir>/plugins`, read as
//! **data**.
//!
//! One directory per plugin, each holding an [`MANIFEST_FILENAME`] manifest that declares
//! who the plugin is, what shape it has, and — for a provider — which trigger/worker kinds
//! it supplies, with the settings vocabulary, duration-typed keys and host requirements of
//! each. [`ProviderRegistry`](crate::factories::ProviderRegistry) folds those kinds in
//! beside its compiled-in ones, so a config naming a plugin kind resolves.
//!
//! **Two manifest protocols.** A `proto = 1` manifest declares the untyped
//! `[[trigger]]`/`[[worker]]`/`[[command]]` lists above, which a v1 config reads. A
//! `proto = 2` manifest declares typed `[[kind]]`/`[[action]]`/`[[withable]]` tables
//! instead, read by [`crate::manifest_v2`] into the schema a v2 config's checker
//! reads ([`Plugins::lang_schemas`]). Its trigger kinds are registered under
//! `<install>.<kind>` (`@acme/kanban.card`), the spelling a lowered v2 service names and no
//! v1 config writes. A proto 2 companion's typed `[config]` still folds into the v1
//! `plugin NAME { … }` vocabulary, so a v1 config runs it.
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
//! [`load_from`](Plugins::load_from) is **pure over a path**: it takes the root to walk and
//! the built-in vocabulary to refuse collisions against, and names no vendor and no
//! environment variable. [`Plugins::discover`] is the one-line wrapper that resolves the
//! real root through [`paths::plugins_dir`](crate::paths::plugins_dir), and only the
//! registry's discovery constructors reach it.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use unicode_width::UnicodeWidthStr;

use afkd_config::ConfigError;
use afkd_engine::readiness::HostRequirement;

use crate::manifest_v2;

/// The plugin protocol versions this build speaks (ADR-0082 §6), each covering a
/// manifest's format and the wire its program speaks. Their **own** integers, deliberately
/// not the control wire's: the two evolve for different reasons, and a plugin author reads
/// these. Proto 1 is the untyped manifest a v1 config reads; proto 2 the typed one of
/// config language v2 (ADR-0083), whose trigger wire is proto 1's plus the `call` request
/// a hook's plugin actions send and the `values` its `hello` reply supplies.
pub(crate) const PROTO_V1: u32 = 1;
/// See [`PROTO_V1`].
pub(crate) const PROTO_V2: u32 = 2;

/// Whether this build speaks plugin protocol `proto`.
pub(crate) fn speaks(proto: u32) -> bool {
    matches!(proto, PROTO_V1 | PROTO_V2)
}

/// The refusal of a manifest declaring a protocol this build does not speak.
fn unspoken(proto: u32) -> String {
    format!("declares plugin protocol {proto}; this afkd speaks {PROTO_V1} and {PROTO_V2}")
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
/// only a `companion` may declare a `[config]` vocabulary; a `conf-pack` is listed and
/// otherwise inert in this slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Shape {
    /// Supplies trigger and/or worker kinds — the shape this slice resolves.
    Provider,
    /// A program the daemon runs **alongside itself** for as long as it runs — a web UI
    /// on a port, a notifier, an exporter. Like everything else afkd runs it is
    /// configured from the `.conf`, by a `plugin NAME { … }` block whose vocabulary the
    /// manifest's `[config]` table declares.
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
    /// The `[config]` table a **companion** declares its own settings vocabulary in —
    /// shape-conditional like `exec`, and for the same reason: only a companion has a
    /// `plugin NAME { … }` block to be configured by, so a `provider` or a `conf-pack`
    /// carrying one is a contradiction rather than a harmless extra key. Absent means
    /// "takes no settings", so a companion's block may still be written, but only empty.
    #[serde(default)]
    config: Option<ConfigDecl>,
    #[serde(default)]
    trigger: Vec<KindDecl>,
    #[serde(default)]
    worker: Vec<KindDecl>,
    /// The `[[command]]` tables: the verbs a `run_plugin NAME VERB` step may name
    /// (ADR-0082, amending §3). Shape-conditional like `exec` and `[config]`: only a
    /// `provider` supplies a command, because a companion is already reachable over
    /// the control socket and a conf pack runs nothing.
    #[serde(default)]
    command: Vec<CommandDecl>,
}

/// One `[[command]]` table: a verb a `run_plugin NAME VERB { … }` step may name, and the
/// vocabulary of the prop bag it takes (ADR-0082, amending §3).
///
/// It carries the three lists a [`KindDecl`] carries, plus `[[command.block]]` for the
/// nested levels — and deliberately **not** `durations` or `requires`: a step bag is
/// lowered to one JSON call and never compared across a reload (which is what `durations`
/// is for), and the host tools a *kind* needs are already probed through the kind that
/// declares them.
#[derive(Debug, Deserialize)]
struct CommandDecl {
    /// The verb as a config writes it (`run_plugin linear comment`).
    verb: String,
    /// Every setting the verb's prop bag may carry.
    #[serde(default)]
    settings: Vec<String>,
    /// The settings the bag must carry.
    #[serde(default)]
    required: Vec<String>,
    /// The settings that may be written more than once (read as a sequence).
    #[serde(default)]
    repeatable: Vec<String>,
    /// The `[[command.block]]` tables: the vocabulary of every **nested** block the bag
    /// may carry, read by the same resolver a kind's `[[block]]` goes through.
    #[serde(default)]
    block: Vec<BlockDecl>,
}

/// The `[config]` table: a companion's own settings vocabulary, declared with exactly the
/// four keys a `[[trigger]]`/`[[worker]]` kind declares and read by the same code — one
/// vocabulary for both, so a companion's block faults byte-identically to a provider's.
#[derive(Debug, Default, Deserialize)]
struct ConfigDecl {
    /// Every setting the `plugin` block may carry.
    #[serde(default)]
    settings: Vec<String>,
    /// The settings the block must carry.
    #[serde(default)]
    required: Vec<String>,
    /// The settings that may be written more than once (read as a sequence).
    #[serde(default)]
    repeatable: Vec<String>,
    /// The settings that hold a duration, so the reload comparison compares `1m` against
    /// `60s` by value rather than by spelling. Stored before anything reads it: the
    /// change that makes the daemon run a companion needs it to decide whether a block changed.
    #[serde(default)]
    durations: Vec<String>,
    /// The `[[config.block]]` tables: the vocabulary of every **nested** block the
    /// `plugin` block may carry, read by the same code a kind's is.
    #[serde(default)]
    block: Vec<BlockDecl>,
}

/// One `[[trigger]]`/`[[worker]]` table: a kind and everything the four in-tree readers
/// need to treat it exactly as they treat a compiled-in one.
#[derive(Debug, Deserialize)]
struct KindDecl {
    kind: String,
    /// Every setting the kind's block may carry — the `allowed` half of
    /// [`SettingsTree::reject_unknown`](afkd_config::SettingsTree::reject_unknown).
    #[serde(default)]
    settings: Vec<String>,
    /// The settings the block must carry.
    #[serde(default)]
    required: Vec<String>,
    /// The settings that may be written more than once (read as a sequence).
    #[serde(default)]
    repeatable: Vec<String>,
    /// The settings that hold a duration, so a reload compares `1m` against `60s` by
    /// value rather than by spelling (ADR-0028 amendment).
    #[serde(default)]
    durations: Vec<String>,
    /// The host tools the kind needs at run time, which `doctor` probes.
    #[serde(default)]
    requires: Vec<RequirementDecl>,
    /// The `[[trigger.block]]`/`[[worker.block]]` tables: the vocabulary of every
    /// **nested** block the kind's block may carry, one table per dotted path.
    #[serde(default)]
    block: Vec<BlockDecl>,
    /// The word a trigger kind's run ids carry (`…-<run_kind>-<id>-<attempt>`,
    /// ADR-0050 §5). Trigger only; absent means `unit`.
    #[serde(default)]
    run_kind: Option<String>,
    /// The noun the dashboard labels a trigger kind's services with. Trigger only;
    /// absent falls back to the capitalized kind.
    #[serde(default)]
    display_name: Option<String>,
    /// The settings the info view shows for a trigger kind's services, in order.
    /// Trigger only; empty shows none.
    #[serde(default)]
    info_keys: Vec<String>,
}

/// One `[[trigger.block]]`/`[[worker.block]]`/`[[config.block]]` table: the vocabulary of
/// one **nested** block, named by a dotted `path` into the settings tree of the kind (or
/// the companion) declaring it.
///
/// A dotted path rather than TOML nesting (`[[trigger.block.block]]`): the tables are then
/// order-free, flat to read, and each one is independently checkable. Depth is bounded by
/// the DSL's own nesting cap, so a path deeper than a config could ever write is a dead
/// table, not a fault.
///
/// It carries the three lists a kind carries, and deliberately **not** `durations`:
/// `canonicalize_tree` canonicalizes top-level entries only, because a nested key of the
/// same spelling is a different key — and built-ins behave the same way, so a nested
/// `durations` for plugins alone would be a divergence rather than a fix.
#[derive(Debug, Deserialize)]
struct BlockDecl {
    /// The dotted path this vocabulary governs — `on_done`, `on_done.move_to`. Its first
    /// segment is a key of the declaring kind's own `settings`, and every later segment a
    /// key of the `settings` of the `[[block]]` declaring its parent path.
    path: String,
    /// Every setting the nested block may carry.
    #[serde(default)]
    settings: Vec<String>,
    /// The settings the nested block must carry — binding only when the block is written.
    #[serde(default)]
    required: Vec<String>,
    /// The settings that may be written more than once (read as a sequence).
    #[serde(default)]
    repeatable: Vec<String>,
}

/// One `[[trigger.requires]]` table: a program that must resolve on `PATH` and run.
#[derive(Debug, Deserialize)]
struct RequirementDecl {
    executable: String,
    /// The benign, idempotent arguments the probe spawns it with. Empty runs the bare
    /// program, exactly as [`HostRequirement::Executable`] documents.
    #[serde(default)]
    probe_args: Vec<String>,
}

/// A validated settings-vocabulary declaration — a provider's kind, or a companion's own
/// `[config]` table: what the registry, the settings validator, the schema and `doctor`
/// each read. One record for both, so `allowed()`/`required()`/`repeatable()` serve a
/// `plugin` block exactly as they serve a `trigger`/`worker` one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PluginKind {
    /// The plugin that provides it — named in every message about this kind, so an
    /// operator knows which directory to look in.
    pub(crate) plugin: String,
    /// The kind as a config writes it (`trigger linear { … }`).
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
    settings: Vec<String>,
    required: Vec<String>,
    repeatable: Vec<String>,
    /// The duration-typed keys, owned — [`RegistrySchema`](crate::factories::RegistrySchema)
    /// precomputes its borrowed view of these.
    pub(crate) durations: Vec<String>,
    /// The host requirements this kind declares, already lowered to the engine's carriage
    /// so the build folds them in without re-reading the manifest.
    pub(crate) requires: Vec<HostRequirement>,
    /// The vocabulary of every **nested** block, keyed by its dotted path — the resolved
    /// `[[block]]` tables. A `BTreeMap` so equality and iteration stay deterministic, and
    /// empty for a manifest that declares none, which is exactly "every nested block is
    /// refused".
    blocks: BTreeMap<String, BlockVocab>,
    /// A trigger kind's run-id word, validated as a run-id component; `None` for
    /// every other record, and for a trigger kind that declares none.
    pub(crate) run_kind: Option<String>,
    /// A trigger kind's dashboard noun; `None` falls back to the capitalized kind.
    pub(crate) display_name: Option<String>,
    /// A trigger kind's info-view rows, in declaration order, each beside whether the
    /// key is `repeatable` — resolved once here, so the dashboard renders a list key as
    /// a list without re-reading the vocabulary.
    pub(crate) info_keys: Vec<(String, bool)>,
    /// The typed schema of the plugin that provides it — `Some` **iff** its manifest is
    /// proto 2, whose trigger hooks call the actions and read the values it declares.
    pub(crate) schema: Option<Arc<afkd_lang::PluginSchema>>,
}

/// A proto 2 provider whose actions code may call (lang-v2 §16.3), or whose withables it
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

/// One resolved [`BlockDecl`]: what a nested block at one path may carry. Owned, because
/// [`PluginKind`] is what outlives the manifest text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BlockVocab {
    settings: Vec<String>,
    required: Vec<String>,
    repeatable: Vec<String>,
}

/// The vocabulary governing **one level** of a settings tree: the kind's own three lists
/// at the root, a `[[block]]` table's below it.
///
/// Borrowed and uniform, so validation and lowering each have exactly one code path for
/// level 0 and level N — which is what makes a `repeatable` key an array at *every* depth
/// by construction rather than by a second copy of the rule.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Vocab<'a> {
    settings: &'a [String],
    required: &'a [String],
    repeatable: &'a [String],
}

impl<'a> Vocab<'a> {
    /// The `allowed` argument for
    /// [`reject_unknown`](afkd_config::SettingsTree::reject_unknown).
    pub(crate) fn allowed(&self) -> Vec<&'a str> {
        self.settings.iter().map(String::as_str).collect()
    }

    /// The `repeatable` argument for
    /// [`reject_unknown`](afkd_config::SettingsTree::reject_unknown), and the keys
    /// lowering opens an array for.
    pub(crate) fn repeatable(&self) -> Vec<&'a str> {
        self.repeatable.iter().map(String::as_str).collect()
    }

    /// The settings a block at this level must carry.
    pub(crate) fn required(&self) -> impl Iterator<Item = &'a str> {
        self.required.iter().map(String::as_str)
    }
}

/// The path of `key` written inside the block at `parent` — the **one** spelling both
/// consumers use, so validation and lowering can never look a level up under different
/// names and silently disagree about its cardinality.
pub(crate) fn child_path(parent: &str, key: &str) -> String {
    if parent.is_empty() {
        key.to_string()
    } else {
        format!("{parent}.{key}")
    }
}

impl PluginKind {
    /// The vocabulary governing the block at `path`, or `None` when the manifest declares
    /// none — and that `None` **is** the "no `[[block]]` declared here" fault, for a
    /// nested path, which is what turns a pass-through into a diagnostic.
    ///
    /// The empty path is the kind's own three lists, so level 0 is reached through the
    /// same lookup as level N and neither consumer carries a special case for the root.
    pub(crate) fn vocab_at(&self, path: &str) -> Option<Vocab<'_>> {
        if path.is_empty() {
            return Some(self.root());
        }
        self.blocks.get(path).map(|block| Vocab {
            settings: &block.settings,
            required: &block.required,
            repeatable: &block.repeatable,
        })
    }

    /// The kind's own vocabulary: [`Self::vocab_at`] at the root, which is total.
    ///
    /// The three flat lists are read **only** through this, so the level a config's
    /// `trigger linear { … }` block sits at is reached by the same lookup as every level
    /// below it — there is no second reading of the same fields to drift from it.
    pub(crate) fn root(&self) -> Vocab<'_> {
        Vocab {
            settings: &self.settings,
            required: &self.required,
            repeatable: &self.repeatable,
        }
    }

    /// A companion carrying no settings at all, for a fixture that needs an
    /// [`InstalledPlugin`] to *be* a companion without saying anything about its
    /// vocabulary — the shape half of the `config.is_some() == (shape == Companion)`
    /// invariant, spelled once so no fixture hand-rolls a `PluginKind`.
    #[cfg(test)]
    pub(crate) fn companion_stub(name: &str) -> Self {
        PluginKind::companion(
            name,
            PROTO_V1,
            Path::new(""),
            &ConfigDecl::default(),
            BTreeMap::new(),
        )
    }

    /// The companion's own vocabulary, lowered from its manifest's `[config]` table
    /// (ADR-0082 §1) — the same record a kind lowers to, so the one
    /// [`validate_plugin_settings`](crate::factories) judges both.
    ///
    /// `kind` is the plugin's **name**: a companion has no kind, and the name is what
    /// every fault about its block should say. `exec` is the resolved program, carried
    /// for the change that makes the daemon spawn it; nothing runs it here.
    fn companion(
        name: &str,
        proto: u32,
        exec: &Path,
        decl: &ConfigDecl,
        blocks: BTreeMap<String, BlockVocab>,
    ) -> Self {
        PluginKind {
            plugin: name.to_string(),
            kind: name.to_string(),
            proto,
            exec: exec.to_path_buf(),
            settings: decl.settings.clone(),
            required: decl.required.clone(),
            repeatable: decl.repeatable.clone(),
            durations: decl.durations.clone(),
            // A companion declares no host requirements: `[config]` has no `requires`
            // twin, so `doctor` does not probe a companion's tools (a later change).
            requires: Vec::new(),
            blocks,
            run_kind: None,
            display_name: None,
            info_keys: Vec::new(),
            schema: None,
        }
    }

    /// Trigger kind — or, when `worker`, worker kind — `kind` of proto 2 plugin `name`,
    /// read off its typed `schema`: every key afkd checks it against (§13.8's claim keys or
    /// §9.1's common agent keys included) but its hook slots, which are code rather than
    /// settings, a `list` key repeatable and a `duration` one a duration. It declares no
    /// nested block and no host requirement, and a v2 config's checker has already typed
    /// its block.
    fn v2_kind(
        name: &str,
        kind: &str,
        exec: &Path,
        decl: &afkd_lang::schema::KindSchema,
        schema: &Arc<afkd_lang::PluginSchema>,
        worker: bool,
    ) -> Self {
        use afkd_lang::ValueType;
        let checked = afkd_lang::schema::plugin_kind(decl, worker);
        let keys: Vec<_> = checked
            .settings
            .keys
            .iter()
            .filter(|key| !matches!(key.ty, ValueType::Slot(_)))
            .collect();
        let names = |pick: fn(&afkd_lang::schema::Key) -> bool| {
            keys.iter()
                .filter(|key| pick(key))
                .map(|key| key.name.clone())
                .collect()
        };
        PluginKind {
            plugin: name.to_string(),
            kind: kind.to_string(),
            proto: PROTO_V2,
            exec: exec.to_path_buf(),
            settings: names(|_| true),
            required: names(|key| key.required),
            repeatable: names(|key| matches!(key.ty, ValueType::List(_))),
            durations: names(|key| matches!(key.ty, ValueType::Duration)),
            requires: Vec::new(),
            blocks: BTreeMap::new(),
            run_kind: None,
            display_name: None,
            info_keys: Vec::new(),
            schema: Some(Arc::clone(schema)),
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
    /// What it provides, already worded, in declaration order; empty for a shape that
    /// provides none. Proto 1 words its kinds as a v1 config does (`trigger linear`,
    /// `worker linear`), proto 2 everything as a v2 config does (`service kanban`,
    /// `agent kanban.fast`, `action kanban.move_to`).
    pub(crate) kinds: Vec<String>,
    /// The skills it supplies (ADR-0082 amendment), each the **leaf** name of a directory
    /// under its `skills/` holding a `SKILL.md`, sorted; empty for the common case of a
    /// plugin carrying no `skills/` at all. A config reaches one as `<plugin>/<skill>`,
    /// so the prefix is this plugin's [`name`](Self::name) and the collision-freedom
    /// between two plugins is structural. Every shape may supply skills: a skill is data,
    /// so the shape rules that gate `exec` do not apply.
    pub(crate) skills: Vec<String>,
    /// The vocabulary its `plugin NAME { … }` block is judged against — `Some` **iff**
    /// the shape is [`Shape::Companion`], and then possibly empty (a companion with no
    /// `[config]` table takes an empty block and nothing else). That invariant is what
    /// lets the block check read "not a companion" off this one field.
    pub(crate) config: Option<PluginKind>,
    /// The plugin's own directory under the plugins root — where discovery found it, so
    /// it is **carried** rather than re-derived from the environment (the registry's
    /// posture everywhere else). It is the working directory a companion's child runs in;
    /// `config.exec`'s parent is *not* it, because a manifest may write `exec = "bin/web"`.
    pub(crate) dir: PathBuf,
    /// What a v2 config's checker reads of it — `Some` **iff** its manifest is proto 2.
    pub(crate) schema: Option<afkd_lang::PluginSchema>,
    /// The `[[value]]`s its proto 2 manifest still declares, by name, which are not read:
    /// a plugin exposes no values. Install refuses a plugin that has any
    /// ([`values_refusal`]), and a v2 config load warns that they are ignored
    /// ([`Plugins::ignored_value_manifests`]). Empty for proto 1.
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
    triggers: BTreeMap<String, PluginKind>,
    /// The proto 2 plugins' trigger kinds, keyed `<install>.<kind>` — apart from
    /// `triggers`, whose v1 vocabulary (the listing, the collision refusal, the schema a
    /// v1 config is checked against) they are not part of.
    v2_triggers: BTreeMap<String, PluginKind>,
    workers: BTreeMap<String, PluginKind>,
    /// The proto 2 plugins' worker kinds, keyed `<install>.<kind>` — `v2_triggers`' twin,
    /// apart from `workers` for the same reason.
    v2_workers: BTreeMap<String, PluginKind>,
    /// The commands the installed providers supply (ADR-0082, amending §3), keyed
    /// `(plugin, verb)`. A **tuple** key rather than a joined string: a scoped plugin
    /// name already contains `/`, so any separator would be ambiguous — and unlike a
    /// kind, a verb is namespaced by its plugin, so two plugins may both declare
    /// `comment`.
    commands: BTreeMap<(String, String), PluginKind>,
    /// The proto 2 providers that declare actions, keyed by install name: what a plugin
    /// action outside its service's own trigger child starts a child of.
    v2_actions: BTreeMap<String, ActionProvider>,
}

/// The compiled-in kind vocabulary a manifest may not shadow, passed **in** so this module
/// names no vendor and the registry stays the one place that does.
pub(crate) struct Builtins<'a> {
    pub(crate) triggers: &'a [&'a str],
    pub(crate) workers: &'a [&'a str],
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
    pub(crate) fn load_from(root: &Path, builtins: Builtins<'_>) -> (Self, Vec<ConfigError>) {
        let mut plugins = Plugins::default();
        let mut faults: Vec<ConfigError> = Vec::new();

        for dir in sorted_dirs(root) {
            let leaf = file_name_of(&dir);
            if leaf.starts_with('@') {
                plugins.load_scope(&dir, &leaf, &builtins, &mut faults);
                continue;
            }
            let manifest_path = dir.join(MANIFEST_FILENAME);
            if !manifest_path.is_file() {
                continue;
            }
            match plugins.load_one(&dir, &manifest_path, &leaf, &builtins) {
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
    fn load_scope(
        &mut self,
        dir: &Path,
        scope: &str,
        builtins: &Builtins<'_>,
        faults: &mut Vec<ConfigError>,
    ) {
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
                self.load_one(&inner, &manifest_path, &expected, builtins)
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
    fn load_one(
        &mut self,
        dir: &Path,
        manifest_path: &Path,
        expected: &str,
        builtins: &Builtins<'_>,
    ) -> Result<(), String> {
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

        if manifest.proto == PROTO_V2 {
            return self.load_v2(dir, manifest, &text, expected, exec);
        }

        let declares_kinds = !manifest.trigger.is_empty() || !manifest.worker.is_empty();
        if declares_kinds && manifest.shape != Shape::Provider {
            return Err(format!(
                "declares kinds, but its shape is `{}`; only a `provider` provides kinds",
                manifest.shape
            ));
        }
        // The same rule for `[[command]]`, and for the same reason: a `run_plugin` step
        // dispatches to a per-invocation child, which a conf pack has not got and a
        // companion does not need — it is already a control-socket client.
        if !manifest.command.is_empty() && manifest.shape != Shape::Provider {
            return Err(format!(
                "declares commands, but its shape is `{}`; only a `provider` supplies \
                 a command",
                manifest.shape
            ));
        }

        // What the shape says about a `[config]` table, exactly as the `exec` rule above
        // says what it says about an executable: a `plugin NAME { … }` block says "run
        // this, with these settings", so only the one shape the daemon runs has anywhere
        // to be configured. A provider's settings are per *use* and live in the
        // `trigger`/`worker` block that names its kind; a conf pack has no settings at all.
        let config = match (manifest.shape, &manifest.config) {
            (Shape::Companion, decl) => {
                // A companion's own vocabulary is cross-checked exactly as a kind's is —
                // and for the sharper reason that `reject_unknown`'s subset
                // `debug_assert` would otherwise fire at the first config that used it.
                // A companion with no table lowers to four empty lists, so any key in
                // its block is the ordinary unknown-setting fault and only an empty
                // block passes.
                let empty = ConfigDecl::default();
                let decl = decl.as_ref().unwrap_or(&empty);
                for (label, keys) in [
                    ("required", &decl.required),
                    ("repeatable", &decl.repeatable),
                    ("durations", &decl.durations),
                ] {
                    if let Some(stray) = stray_setting(keys, &decl.settings) {
                        return Err(format!(
                            "declares `[config]` with `{label}` key `{stray}`, \
                             which is not one of its `settings`"
                        ));
                    }
                }
                // And its `[[config.block]]` tables, through the same resolver a kind's
                // go through — one nested vocabulary for both shapes.
                let blocks = check_blocks(&decl.block, &decl.settings)
                    .map_err(|problem| format!("declares `[config]` with {problem}"))?;
                // Every companion has an `exec` — the shape rule above already refused
                // one without — so this `else` cannot be taken. It is spelled as that
                // same refusal rather than an `expect`, because this crate carries no
                // panic path (`clippy::expect_used` is denied).
                let Some(exec) = exec.as_ref() else {
                    return Err(format!(
                        "declares no `exec`; a `{}` is an executable, and only a \
                         `conf-pack` ships none",
                        manifest.shape
                    ));
                };
                Some(PluginKind::companion(
                    expected, PROTO_V1, exec, decl, blocks,
                ))
            }
            (_, None) => None,
            (shape, Some(_)) => {
                return Err(format!(
                    "declares a `[config]` table, but its shape is `{shape}`; only a \
                     `companion` is configured by a `plugin` block"
                ))
            }
        };

        // Validate both kind lists **before** inserting either, so a manifest whose second
        // declaration is bad contributes nothing at all rather than half of itself. Only a
        // shape with an `exec` reaches the check at all: a kind names the program it
        // spawns, and the one shape without an executable is the one the check above has
        // already refused for declaring kinds, so both lists are empty by construction.
        let (triggers, workers, commands) = match &exec {
            Some(exec) => (
                self.check_kinds(expected, &manifest.trigger, "trigger", builtins, exec)?,
                self.check_kinds(expected, &manifest.worker, "worker", builtins, exec)?,
                check_commands(expected, &manifest.command, exec)?,
            ),
            None => (Vec::new(), Vec::new(), Vec::new()),
        };

        let kinds = triggers
            .iter()
            .map(|decl| format!("trigger {}", decl.kind))
            .chain(workers.iter().map(|decl| format!("worker {}", decl.kind)))
            // A command is listed beside the kinds, worded as a config reaches it, so
            // `afkd plugins` shows the whole surface a provider offers.
            .chain(commands.iter().map(|decl| format!("command {}", decl.kind)))
            .collect();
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
            kinds,
            skills,
            config,
            dir: dir.to_path_buf(),
            schema: None,
            ignored_values: Vec::new(),
        });
        for decl in triggers {
            self.triggers.insert(decl.kind.clone(), decl);
        }
        for decl in workers {
            self.workers.insert(decl.kind.clone(), decl);
        }
        for decl in commands {
            self.commands
                .insert((decl.plugin.clone(), decl.kind.clone()), decl);
        }
        Ok(())
    }

    /// The rest of [`Self::load_one`] for a proto 2 manifest, its header already held to
    /// the rules every manifest shares: its typed tables read by [`manifest_v2::read`].
    ///
    /// A v2 config's checker reaches its kinds through [`Self::lang_schemas`], in the
    /// plugin's own namespace, and a provider's trigger and worker kinds are registered
    /// under `<install>.<kind>` for the lowered service and agent to run — so there is no
    /// cross-plugin kind collision to refuse, and two plugins may share a leaf.
    fn load_v2(
        &mut self,
        dir: &Path,
        manifest: Manifest,
        text: &str,
        name: &str,
        exec: Option<PathBuf>,
    ) -> Result<(), String> {
        // A proto 1 table in a proto 2 manifest is a half-converted one, refused by name
        // rather than tolerated as an unknown field and silently providing nothing.
        let v1_config = manifest.config.as_ref().is_some_and(|c| {
            !(c.settings.is_empty()
                && c.required.is_empty()
                && c.repeatable.is_empty()
                && c.durations.is_empty()
                && c.block.is_empty())
        });
        for (table, stale) in [
            ("[[trigger]]", !manifest.trigger.is_empty()),
            ("[[worker]]", !manifest.worker.is_empty()),
            ("[[command]]", !manifest.command.is_empty()),
            ("`[config]` list", v1_config),
        ] {
            if stale {
                return Err(format!(
                    "declares a {table}, the proto 1 spelling; a proto 2 manifest declares \
                     `[[kind]]`, `[[action]]` and `[[config.setting]]` tables"
                ));
            }
        }
        let install = install_name(name);
        let read = manifest_v2::read(text, &install, manifest.shape)?;
        if let (Shape::Provider, Some(exec)) = (manifest.shape, exec.as_ref()) {
            let schema = Arc::new(read.schema.clone());
            for (kind, decl) in &schema.triggers {
                self.v2_triggers.insert(
                    format!("{install}.{kind}"),
                    PluginKind::v2_kind(name, kind, exec, decl, &schema, false),
                );
            }
            for (kind, decl) in &schema.workers {
                self.v2_workers.insert(
                    format!("{install}.{kind}"),
                    PluginKind::v2_kind(name, kind, exec, decl, &schema, true),
                );
            }
            if !(schema.actions.is_empty() && schema.withables.is_empty()) {
                self.v2_actions.insert(
                    install.clone(),
                    ActionProvider {
                        plugin: name.to_string(),
                        install: install.clone(),
                        exec: exec.clone(),
                        proto: PROTO_V2,
                        schema,
                    },
                );
            }
        }
        let config = match (read.config_vocab, exec.as_ref()) {
            (Some(vocab), Some(exec)) => {
                let decl = ConfigDecl {
                    settings: vocab.settings,
                    required: vocab.required,
                    repeatable: vocab.repeatable,
                    durations: vocab.durations,
                    block: Vec::new(),
                };
                Some(PluginKind::companion(
                    name,
                    PROTO_V2,
                    exec,
                    &decl,
                    BTreeMap::new(),
                ))
            }
            _ => None,
        };
        self.installed.push(InstalledPlugin {
            name: name.to_string(),
            version: manifest.version,
            proto: PROTO_V2,
            shape: manifest.shape,
            source: manifest.source.into_inner(),
            kinds: read.listing,
            skills: skills_in(&dir.join(SKILLS_SUBDIR)),
            config,
            dir: dir.to_path_buf(),
            schema: Some(read.schema),
            ignored_values: read.ignored_values,
        });
        Ok(())
    }

    /// Validate one manifest's `role` declarations against the built-in vocabulary, what
    /// is already loaded, and the manifest's own self-coherence — returning the lowered
    /// [`PluginKind`]s, or the one-line problem that refuses the whole manifest. `name` is
    /// the plugin's, as it is installed.
    fn check_kinds(
        &self,
        name: &str,
        decls: &[KindDecl],
        role: &str,
        builtins: &Builtins<'_>,
        exec: &Path,
    ) -> Result<Vec<PluginKind>, String> {
        let (builtin_kinds, loaded) = match role {
            "trigger" => (builtins.triggers, &self.triggers),
            _ => (builtins.workers, &self.workers),
        };
        let mut out: Vec<PluginKind> = Vec::with_capacity(decls.len());
        for decl in decls {
            if decl.kind.trim().is_empty() {
                return Err(format!("declares a {role} with an empty `kind`"));
            }
            // A plugin may never shadow a built-in: a config that means `trigger interval`
            // must always get afkd's own, whatever is installed.
            if builtin_kinds.contains(&decl.kind.as_str()) {
                return Err(format!(
                    "declares {role} kind `{}`, which is built in",
                    decl.kind
                ));
            }
            if let Some(other) = loaded.get(&decl.kind) {
                return Err(format!(
                    "declares {role} kind `{}`, which plugin `{}` already provides",
                    decl.kind, other.plugin
                ));
            }
            if let Some(twin) = out.iter().find(|held| held.kind == decl.kind) {
                return Err(format!("declares {role} kind `{}` twice", twin.kind));
            }
            // `required`/`repeatable`/`durations` name keys the block may carry, so a name
            // outside `settings` is either a typo or a key nobody allows — and a
            // `repeatable` outside `settings` would trip `reject_unknown`'s own
            // subset `debug_assert` at the first config that used the kind.
            for (label, keys) in [
                ("required", &decl.required),
                ("repeatable", &decl.repeatable),
                ("durations", &decl.durations),
            ] {
                if let Some(stray) = stray_setting(keys, &decl.settings) {
                    return Err(format!(
                        "declares {role} kind `{}` with `{label}` key `{stray}`, \
                         which is not one of its `settings`",
                        decl.kind
                    ));
                }
            }
            // The nested vocabulary, resolved against the kind's own `settings`. After
            // this every `[[block]]` names a level a config could actually write, and
            // every level a config writes has exactly one vocabulary.
            let blocks = check_blocks(&decl.block, &decl.settings).map_err(|problem| {
                format!("declares {role} kind `{}` with {problem}", decl.kind)
            })?;
            check_presentation(decl, role).map_err(|problem| {
                format!("declares {role} kind `{}` with {problem}", decl.kind)
            })?;
            out.push(PluginKind {
                plugin: name.to_string(),
                kind: decl.kind.clone(),
                proto: PROTO_V1,
                exec: exec.to_path_buf(),
                settings: decl.settings.clone(),
                required: decl.required.clone(),
                repeatable: decl.repeatable.clone(),
                durations: decl.durations.clone(),
                requires: decl
                    .requires
                    .iter()
                    .map(|req| HostRequirement::Executable {
                        program: req.executable.clone(),
                        probe_args: req.probe_args.clone(),
                    })
                    .collect(),
                blocks,
                run_kind: decl.run_kind.clone(),
                display_name: decl.display_name.clone(),
                info_keys: decl
                    .info_keys
                    .iter()
                    .map(|key| (key.clone(), decl.repeatable.contains(key)))
                    .collect(),
                schema: None,
            });
        }
        Ok(out)
    }

    /// The plugin-provided trigger kind `kind`, if one provides it: a proto 1 kind by its
    /// name, a proto 2 one as `<install>.<kind>`.
    pub(crate) fn trigger(&self, kind: &str) -> Option<&PluginKind> {
        self.triggers
            .get(kind)
            .or_else(|| self.v2_triggers.get(kind))
    }

    /// The plugin-provided worker kind `kind`, if one provides it: a proto 1 kind by its
    /// name, a proto 2 one as `<install>.<kind>`.
    pub(crate) fn worker(&self, kind: &str) -> Option<&PluginKind> {
        self.workers.get(kind).or_else(|| self.v2_workers.get(kind))
    }

    /// Every proto 2 provider that declares actions or withables, keyed by install name —
    /// the table the per-call adapter is built over.
    pub(crate) fn action_providers(&self) -> &BTreeMap<String, ActionProvider> {
        &self.v2_actions
    }

    /// The command `verb` plugin `name` supplies, if it declares one (ADR-0082,
    /// amending §3).
    pub(crate) fn command(&self, name: &str, verb: &str) -> Option<&PluginKind> {
        self.commands.get(&(name.to_string(), verb.to_string()))
    }

    /// Every verb plugin `name` declares, sorted — the candidate set for a "did you
    /// mean …?" on a `run_plugin` step naming a verb it does not.
    pub(crate) fn command_verbs(&self, name: &str) -> Vec<&str> {
        self.commands
            .keys()
            .filter(|(plugin, _)| plugin == name)
            .map(|(_, verb)| verb.as_str())
            .collect()
    }

    /// Every command the installed providers supply, keyed `(plugin, verb)` — the table
    /// the dispatch adapter is built over, so it resolves a step with no registry borrow.
    pub(crate) fn commands(&self) -> &BTreeMap<(String, String), PluginKind> {
        &self.commands
    }

    /// Every plugin-provided trigger kind, sorted (the map is a `BTreeMap`).
    pub(crate) fn trigger_kinds(&self) -> impl Iterator<Item = &str> {
        self.triggers.keys().map(String::as_str)
    }

    /// Every plugin-provided worker kind, sorted.
    pub(crate) fn worker_kinds(&self) -> impl Iterator<Item = &str> {
        self.workers.keys().map(String::as_str)
    }

    /// Every plugin-provided **trigger** declaration — the walk
    /// [`RegistrySchema`](crate::factories::RegistrySchema) precomputes its borrowed
    /// duration view from.
    pub(crate) fn trigger_declarations(&self) -> impl Iterator<Item = (&str, &PluginKind)> {
        self.triggers
            .iter()
            .map(|(kind, decl)| (kind.as_str(), decl))
    }

    /// Every plugin-provided **worker** declaration, [`Self::trigger_declarations`]'s twin.
    pub(crate) fn worker_declarations(&self) -> impl Iterator<Item = (&str, &PluginKind)> {
        self.workers
            .iter()
            .map(|(kind, decl)| (kind.as_str(), decl))
    }

    /// The installed plugins, in discovery (sorted-directory) order.
    pub(crate) fn installed(&self) -> &[InstalledPlugin] {
        &self.installed
    }

    /// The installed plugin named `name`, if one is. **Byte-exact**, like everything else
    /// about a plugin name: the name *is* the directory name, so `WebUI` and `webui` are
    /// two different plugins.
    pub(crate) fn installed_by_name(&self, name: &str) -> Option<&InstalledPlugin> {
        self.installed.iter().find(|p| p.name == name)
    }

    /// The installed plugin a v2 config names `install`, if one is — by its install name as
    /// [`Self::lang_installed`] gives it, so a flat `webui/` answers to `@local/webui`. The
    /// inverse of `lang_installed`, and the lookup every v2 name goes through:
    /// [`Self::installed_by_name`] is the v1 `plugin` block's byte-exact directory lookup.
    pub(crate) fn installed_by_install_name(&self, install: &str) -> Option<&InstalledPlugin> {
        self.installed
            .iter()
            .find(|p| install_name(&p.name) == install)
    }

    /// Every installed plugin's name, in discovery order — the candidate set for a
    /// "did you mean …?" hint on a `plugin` block naming nothing installed.
    pub(crate) fn installed_names(&self) -> Vec<&str> {
        self.installed.iter().map(|p| p.name.as_str()).collect()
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

    /// The schema of every installed proto 2 plugin, keyed by its install name as
    /// [`Self::lang_installed`] gives it: what a v2 config's checker reads. A proto 1
    /// plugin has none.
    pub(crate) fn lang_schemas(&self) -> BTreeMap<String, afkd_lang::PluginSchema> {
        self.installed
            .iter()
            .filter_map(|p| Some((install_name(&p.name), p.schema.clone()?)))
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
    pub(crate) fn discover(builtins: Builtins<'_>) -> (Self, Vec<ConfigError>) {
        match crate::paths::plugins_dir() {
            Some(root) => Plugins::load_from(&root, builtins),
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
/// and nothing is checked against the built-in vocabulary, because at peek time the tree is
/// still in staging under whatever name the fetch produced.
#[derive(Debug)]
pub(crate) struct ManifestFacts {
    /// The plugin's name as the manifest declares it; [`install_name`] is the directory it
    /// is placed under.
    pub(crate) name: String,
    /// The version `update` compares to decide whether there is anything to advance.
    pub(crate) version: String,
    /// What the plugin is — a `companion` is what the daemon runs from a `plugin` block,
    /// a `provider` supplies trigger/worker kinds, and a `conf-pack` is config fragments
    /// with no process at all.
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
/// agreement, the kind vocabulary, the settings cross-checks — is [`Plugins::load_from`]'s,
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

/// The first of `keys` that is not also in `settings`, if any — the one subset rule a
/// `[[trigger]]`/`[[worker]]` kind and a companion's `[config]` table are both held to.
///
/// Shared rather than duplicated because `required`/`repeatable`/`durations` name keys the
/// block may carry, so a name outside `settings` is either a typo or a key nobody allows —
/// and a `repeatable` outside `settings` would trip
/// [`SettingsTree::reject_unknown`](afkd_config::SettingsTree::reject_unknown)'s own subset
/// `debug_assert` at the first config that used it. It returns the stray key rather than a
/// sentence: the two callers name what they are declaring differently (a `trigger` kind,
/// versus the `[config]` table), and a shared prefix would read wrong on one of them.
fn stray_setting<'a>(keys: &'a [String], settings: &[String]) -> Option<&'a String> {
    keys.iter().find(|key| !settings.contains(key))
}

/// The longest `run_kind` a trigger kind may declare: it is one word of every run
/// name the kind mints, not an id, so it is held well under the unit id's own bound.
const MAX_RUN_KIND: usize = 32;

/// The widest `display_name` a trigger kind may declare, in terminal columns: it is one
/// dashboard cell.
const MAX_DISPLAY_NAME: usize = 32;

/// Check a kind's three presentation keys (`run_kind`, `display_name`, `info_keys`),
/// returning the clause its caller hangs off `` declares {role} kind `{kind}` with ``.
///
/// All three describe how a *trigger's* runs and services look, so a worker declaring
/// any of them is refused rather than silently ignored. `run_kind` becomes a run-id
/// component, so it takes the unit id's alphabet; `display_name` is a dashboard cell, so
/// it is one printable line of bounded width; and an `info_keys` entry names a setting
/// the block may carry — [`stray_setting`]'s rule — once.
fn check_presentation(decl: &KindDecl, role: &str) -> Result<(), String> {
    if role != "trigger" {
        for (label, declared) in [
            ("run_kind", decl.run_kind.is_some()),
            ("display_name", decl.display_name.is_some()),
            ("info_keys", !decl.info_keys.is_empty()),
        ] {
            if declared {
                return Err(format!("`{label}`, which only a trigger kind carries"));
            }
        }
        return Ok(());
    }
    if let Some(word) = &decl.run_kind {
        if word.is_empty() || word.len() > MAX_RUN_KIND {
            return Err(format!(
                "a `run_kind` that is empty or longer than {MAX_RUN_KIND} characters"
            ));
        }
        if !word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return Err(format!(
                "`run_kind` `{}`, which is not a run-id component (`A-Z a-z 0-9 . _ -`)",
                word.escape_debug()
            ));
        }
    }
    if let Some(name) = &decl.display_name {
        if name.trim().is_empty() {
            return Err("a blank `display_name`".to_string());
        }
        if name.chars().any(char::is_control) {
            return Err(format!(
                "`display_name` `{}`, which carries a control character",
                name.escape_debug()
            ));
        }
        if name.width() > MAX_DISPLAY_NAME {
            return Err(format!(
                "`display_name` `{name}`, which is wider than {MAX_DISPLAY_NAME} columns"
            ));
        }
    }
    if let Some(stray) = stray_setting(&decl.info_keys, &decl.settings) {
        return Err(format!(
            "`info_keys` key `{stray}`, which is not one of its `settings`"
        ));
    }
    for (i, key) in decl.info_keys.iter().enumerate() {
        if decl.info_keys[..i].contains(key) {
            return Err(format!("`info_keys` key `{key}` listed twice"));
        }
    }
    Ok(())
}

/// Why a manifest's `[[block]]` tables do not resolve, as the structured fact rather than
/// a sentence — exactly as [`stray_setting`] returns the stray key rather than a sentence,
/// and for the same reason: the two callers name what they are declaring differently (a
/// `trigger` kind, versus the `[config]` table), so only the prefix differs.
#[derive(Debug, PartialEq, Eq)]
enum BlockProblem {
    /// A `[[block]]` with no `path` at all: there is no level it could govern.
    EmptyPath,
    /// Two tables for one path. One vocabulary per path — a silent last-wins here would
    /// be the very cardinality hole this declaration exists to close, one layer up.
    Duplicate(String),
    /// A segment of `path` that is not in the `settings` of whatever declares it: the
    /// kind's own lists when `parent` is empty, else the `[[block]]` for `parent`.
    StraySegment {
        path: String,
        segment: String,
        parent: String,
    },
    /// A path whose parent path has no `[[block]]`, so there is nothing to hang it off.
    UndeclaredParent { path: String, parent: String },
    /// A `required`/`repeatable` key outside the block's own `settings` — [`stray_setting`]'s
    /// rule, applied one level down.
    StrayKey {
        path: String,
        label: &'static str,
        key: String,
    },
}

impl fmt::Display for BlockProblem {
    /// The clause a caller hangs off its own prefix — a kind's `` declares {role} kind
    /// `{kind}` with `` or the companion's `` declares `[config]` with `` — so one rule is
    /// worded once and both surfaces read alike.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlockProblem::EmptyPath => write!(f, "a `[[block]]` carrying an empty `path`"),
            BlockProblem::Duplicate(path) => {
                write!(f, "two `[[block]]` tables for path `{path}`")
            }
            BlockProblem::StraySegment {
                path,
                segment,
                parent,
            } if parent.is_empty() => write!(
                f,
                "`[[block]]` path `{path}`, whose segment `{segment}` is not one of its \
                 `settings`"
            ),
            BlockProblem::StraySegment {
                path,
                segment,
                parent,
            } => write!(
                f,
                "`[[block]]` path `{path}`, whose segment `{segment}` is not one of the \
                 `settings` of `[[block]]` path `{parent}`"
            ),
            BlockProblem::UndeclaredParent { path, parent } => write!(
                f,
                "`[[block]]` path `{path}`, whose parent path `{parent}` has no `[[block]]`"
            ),
            BlockProblem::StrayKey { path, label, key } => write!(
                f,
                "`[[block]]` path `{path}` carrying `{label}` key `{key}`, which is not \
                 one of its `settings`"
            ),
        }
    }
}

/// Resolve one declaration's `[[block]]` tables against the `settings` of the kind (or
/// companion) that declares them — the nested twin of [`stray_setting`], shared by the
/// `[[trigger]]`/`[[worker]]` path and the `[config]` one.
///
/// **Two passes**, which is what makes the tables order-free: the first builds the map and
/// judges each table on its own (an empty or duplicate `path`, a `required`/`repeatable`
/// key outside its own `settings`); the second resolves every path against the map, so
/// `on_done.move_to` may be written above `on_done`.
fn check_blocks(
    decls: &[BlockDecl],
    settings: &[String],
) -> Result<BTreeMap<String, BlockVocab>, BlockProblem> {
    let mut blocks: BTreeMap<String, BlockVocab> = BTreeMap::new();
    for decl in decls {
        if decl.path.trim().is_empty() {
            return Err(BlockProblem::EmptyPath);
        }
        for (label, keys) in [
            ("required", &decl.required),
            ("repeatable", &decl.repeatable),
        ] {
            if let Some(stray) = stray_setting(keys, &decl.settings) {
                return Err(BlockProblem::StrayKey {
                    path: decl.path.clone(),
                    label,
                    key: stray.clone(),
                });
            }
        }
        let vocab = BlockVocab {
            settings: decl.settings.clone(),
            required: decl.required.clone(),
            repeatable: decl.repeatable.clone(),
        };
        if blocks.insert(decl.path.clone(), vocab).is_some() {
            return Err(BlockProblem::Duplicate(decl.path.clone()));
        }
    }
    // Every path must land somewhere a config could write: its first segment in the
    // declaring kind's own `settings`, and each later one in the `settings` of the block
    // declared for its parent path. A path that resolves nowhere is a table no config can
    // ever reach, which is the `stray_setting` fault one level down.
    for path in blocks.keys() {
        let mut parent = String::new();
        for segment in path.split('.') {
            let allowed = match parent.as_str() {
                "" => settings,
                parent => match blocks.get(parent) {
                    Some(block) => &block.settings,
                    None => {
                        return Err(BlockProblem::UndeclaredParent {
                            path: path.clone(),
                            parent: parent.to_string(),
                        })
                    }
                },
            };
            if !allowed.iter().any(|key| key == segment) {
                return Err(BlockProblem::StraySegment {
                    path: path.clone(),
                    segment: segment.to_string(),
                    parent,
                });
            }
            parent = child_path(&parent, segment);
        }
    }
    Ok(blocks)
}

/// Validate one manifest's `[[command]]` tables and lower them to [`PluginKind`]s —
/// or the one-line problem that refuses the whole manifest (ADR-0082, amending §3).
///
/// A free function, not a `Plugins` method like [`Plugins::check_kinds`], because a verb
/// is namespaced by its plugin: there is no cross-plugin collision to consult the loaded
/// set about, and no built-in vocabulary to shadow. Two plugins may both declare
/// `comment`, and a verb spelled like a step keyword is fine too — `run_plugin linear
/// break` names the plugin, so nothing is ambiguous.
///
/// The lowering reuses [`PluginKind`] verbatim, with `kind = verb`: the record already
/// carries exactly the four things a bag needs judging against, so
/// [`validate_plugin_settings`](crate::factories) judges a command bag with no second
/// validator. `durations`/`requires` are left empty — a `[[command]]` declares neither.
fn check_commands(
    name: &str,
    commands: &[CommandDecl],
    exec: &Path,
) -> Result<Vec<PluginKind>, String> {
    let mut out: Vec<PluginKind> = Vec::with_capacity(commands.len());
    for decl in commands {
        if decl.verb.trim().is_empty() {
            return Err("declares a command with an empty `verb`".to_string());
        }
        if let Some(twin) = out.iter().find(|held| held.kind == decl.verb) {
            return Err(format!("declares command `{}` twice", twin.kind));
        }
        // The same subset rule a kind is held to: a `required`/`repeatable` key outside
        // `settings` is a typo or a key nobody allows, and a stray `repeatable` would
        // trip `reject_unknown`'s own subset `debug_assert` at the first config using it.
        for (label, keys) in [
            ("required", &decl.required),
            ("repeatable", &decl.repeatable),
        ] {
            if let Some(stray) = stray_setting(keys, &decl.settings) {
                return Err(format!(
                    "declares command `{}` with `{label}` key `{stray}`, \
                     which is not one of its `settings`",
                    decl.verb
                ));
            }
        }
        let blocks = check_blocks(&decl.block, &decl.settings)
            .map_err(|problem| format!("declares command `{}` with {problem}", decl.verb))?;
        out.push(PluginKind {
            plugin: name.to_string(),
            kind: decl.verb.clone(),
            proto: PROTO_V1,
            exec: exec.to_path_buf(),
            settings: decl.settings.clone(),
            required: decl.required.clone(),
            repeatable: decl.repeatable.clone(),
            durations: Vec::new(),
            requires: Vec::new(),
            blocks,
            run_kind: None,
            display_name: None,
            info_keys: Vec::new(),
            schema: None,
        });
    }
    Ok(out)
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

    /// The built-in vocabulary the real registry carries, spelled out here so this
    /// module's tests stay pure over a path: `load_from` takes the collision set as an
    /// argument precisely so nothing here has to build a `ProviderRegistry`.
    const BUILTIN_TRIGGERS: &[&str] = &["interval", "fswatch", "webhook"];
    const BUILTIN_WORKERS: &[&str] = &["claude", "codex"];

    fn builtins() -> Builtins<'static> {
        Builtins {
            triggers: BUILTIN_TRIGGERS,
            workers: BUILTIN_WORKERS,
        }
    }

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

    /// A realistic provider manifest: a forge-shaped trigger with a required credential, a
    /// repeatable filter, a duration-typed poll interval, a host tool and a two-level
    /// nested lifecycle vocabulary, plus a worker kind — the shape a real out-of-tree
    /// provider would ship, not a one-key placeholder.
    fn linear_manifest() -> String {
        r#"
name = "linear"
version = "0.3.1"
proto = 1
shape = "provider"
source = "https://github.com/example/afkd-linear"
exec = "afkd-linear"
build = "cargo build --release"

[[trigger]]
kind = "linear"
settings = ["api_key", "team", "poll_interval", "label", "on_done"]
required = ["api_key", "team"]
repeatable = ["label"]
durations = ["poll_interval"]
[[trigger.requires]]
executable = "linear-cli"
probe_args = ["--version"]

[[trigger.block]]
path = "on_done"
settings = ["add_label", "comment", "move_to"]
required = ["comment"]
repeatable = ["add_label"]

[[trigger.block]]
path = "on_done.move_to"
settings = ["at"]

[[worker]]
kind = "linear-bot"
settings = ["model", "think_time"]
durations = ["think_time"]
[[worker.requires]]
executable = "linear-bot"
probe_args = ["--version"]
"#
        .to_string()
    }

    /// A realistic companion manifest: a web UI with a required port, a repeatable
    /// allow-list, a duration-typed refresh and a plain count — the shape a real
    /// out-of-tree companion would ship, not a one-key placeholder.
    fn companion_manifest() -> String {
        r#"
name = "webui"
version = "0.1.0"
proto = 1
shape = "companion"
source = "https://github.com/example/afkd-webui"
exec = "webui"

[config]
settings = ["port", "log_lines", "refresh", "allow"]
required = ["port"]
repeatable = ["allow"]
durations = ["refresh"]
"#
        .trim_start()
        .to_string()
    }

    fn load(root: &Path) -> (Plugins, Vec<ConfigError>) {
        Plugins::load_from(root, builtins())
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
        // Every field the four in-tree readers consume lands: the vocabulary, the
        // cardinality, the duration keys and the host requirement — for BOTH roles.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "linear", &linear_manifest());
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");

        let trigger = plugins
            .trigger("linear")
            .expect("the trigger kind resolves");
        assert_eq!(trigger.plugin, "linear");
        assert_eq!(
            trigger.root().allowed(),
            ["api_key", "team", "poll_interval", "label", "on_done"]
        );
        assert_eq!(trigger.root().repeatable(), ["label"]);
        assert_eq!(
            trigger.root().required().collect::<Vec<_>>(),
            ["api_key", "team"]
        );
        assert_eq!(trigger.durations, ["poll_interval"]);
        assert_eq!(
            trigger.requires,
            vec![HostRequirement::Executable {
                program: "linear-cli".to_string(),
                probe_args: vec!["--version".to_string()],
            }]
        );

        let worker = plugins
            .worker("linear-bot")
            .expect("the worker kind resolves");
        assert_eq!(worker.durations, ["think_time"]);
        assert_eq!(worker.root().allowed(), ["model", "think_time"]);

        // …and the nested vocabulary lands too, at both levels: one `[[trigger.block]]`
        // per dotted path, each carrying its own three lists.
        let on_done = trigger
            .vocab_at("on_done")
            .expect("the declared lifecycle block resolves");
        assert_eq!(on_done.allowed(), ["add_label", "comment", "move_to"]);
        assert_eq!(on_done.repeatable(), ["add_label"]);
        assert_eq!(on_done.required().collect::<Vec<_>>(), ["comment"]);
        assert_eq!(
            trigger
                .vocab_at("on_done.move_to")
                .expect("the second level resolves")
                .allowed(),
            ["at"]
        );
        assert!(
            trigger.vocab_at("on_done.move_to.at").is_none(),
            "a path nobody declared has no vocabulary — which IS the fault a config \
             writing a block there gets"
        );
        assert!(
            trigger.vocab_at("label").is_none(),
            "a settings key with no `[[block]]` takes no block"
        );

        assert_eq!(plugins.trigger_kinds().collect::<Vec<_>>(), ["linear"]);
        assert_eq!(plugins.worker_kinds().collect::<Vec<_>>(), ["linear-bot"]);
        assert_eq!(
            plugins.installed()[0].kinds,
            ["trigger linear", "worker linear-bot"]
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
            "name = \"linear\"\nproto = 1\nshape = \"provider\"\nsource = \"/src\"\n\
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
    fn a_proto_2_provider_is_discovered_with_its_schema_and_registers_its_kinds_by_install() {
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "@acme/kanban",
            &crate::manifest_v2::kanban_fixture("@acme/kanban"),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");

        let kanban = plugins.installed_by_name("@acme/kanban").expect("listed");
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
        let schema = kanban
            .schema
            .as_ref()
            .expect("a proto 2 manifest has a schema");
        assert_eq!(schema.main.as_deref(), Some("card"));
        // Its kinds live in its own namespace, never in the v1 registry: a trigger kind is
        // reached as the `<install>.<kind>` a lowered v2 service names, a worker kind as the
        // one a lowered v2 agent names, never bare.
        assert!(plugins.trigger("card").is_none() && plugins.worker("fast").is_none());
        assert_eq!(
            plugins.trigger_kinds().count(),
            0,
            "nothing in the v1 listing"
        );
        let card = plugins
            .trigger("@acme/kanban.card")
            .expect("the main trigger kind, by install");
        assert_eq!(
            (card.plugin.as_str(), card.kind.as_str(), card.proto),
            ("@acme/kanban", "card", PROTO_V2)
        );
        assert_eq!(card.exec, tmp.path().join("@acme/kanban/afkd-kanban"));
        assert_eq!(card.schema.as_deref(), Some(schema));
        let allowed = card.root().allowed();
        for key in ["board", "labels", "limits", "poll_interval", "max_attempts"] {
            assert!(allowed.contains(&key), "{key} in {allowed:?}");
        }
        for hook in ["on_claim", "on_done", "on_park", "on_fail"] {
            assert!(
                !allowed.contains(&hook),
                "a hook slot is code, not a setting"
            );
        }
        assert_eq!(card.root().repeatable(), ["labels"]);
        assert_eq!(card.root().required().collect::<Vec<_>>(), ["board"]);
        assert!(plugins.trigger("@acme/kanban.pr").is_some());
        assert!(
            plugins.trigger("@acme/kanban.fast").is_none(),
            "a worker is no trigger"
        );

        assert_eq!(
            plugins.worker_kinds().count(),
            0,
            "nothing in the v1 listing"
        );
        let fast = plugins
            .worker("@acme/kanban.fast")
            .expect("the worker kind, by install");
        assert_eq!(
            (fast.plugin.as_str(), fast.kind.as_str(), fast.proto),
            ("@acme/kanban", "fast", PROTO_V2)
        );
        assert_eq!(fast.exec, tmp.path().join("@acme/kanban/afkd-kanban"));
        assert_eq!(fast.schema.as_deref(), Some(schema));
        // Its own key and afkd's common agent keys, as the checker judges its block.
        let allowed = fast.root().allowed();
        for key in ["tier", "timeout", "skills", "session"] {
            assert!(allowed.contains(&key), "{key} in {allowed:?}");
        }
        assert!(
            plugins.worker("@acme/kanban.card").is_none(),
            "a trigger is no worker"
        );
    }

    #[test]
    fn a_proto_2_manifest_carrying_proto_1_tables_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let v2 = crate::manifest_v2::kanban_fixture("@acme/kanban");
        plant(
            tmp.path(),
            "@acme/kanban",
            &format!("{v2}\n[[trigger]]\nkind = \"card\"\n"),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(plugins.is_empty());
        assert_eq!(
            one_problem(&faults),
            "declares a [[trigger]], the proto 1 spelling; a proto 2 manifest declares \
             `[[kind]]`, `[[action]]` and `[[config.setting]]` tables"
        );

        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "@examples/web_ui",
            &companion_manifest()
                .replace("name = \"webui\"", "name = \"@examples/web_ui\"")
                .replace("proto = 1", "proto = 2"),
        );
        let (_, faults) = load(tmp.path());
        assert_eq!(
            one_problem(&faults),
            "declares a `[config]` list, the proto 1 spelling; a proto 2 manifest declares \
             `[[kind]]`, `[[action]]` and `[[config.setting]]` tables"
        );
    }

    #[test]
    fn a_proto_2_companion_config_folds_into_the_v1_block_vocabulary() {
        // A v1 `plugin NAME { … }` block still runs a proto 2 companion: its typed settings
        // lower to the four lists, a `list[…]` one repeatable and a `duration` one compared
        // by value.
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
            .installed_by_name("@examples/web_ui")
            .expect("listed");
        let config = web
            .config
            .as_ref()
            .expect("a companion has a block vocabulary");
        let root = config.root();
        assert_eq!(root.allowed(), ["port", "allow", "refresh", "title"]);
        assert_eq!(root.required().collect::<Vec<_>>(), ["port"]);
        assert_eq!(root.repeatable(), ["allow"]);
        assert_eq!(config.durations, ["refresh"]);
        assert_eq!(
            config.proto, PROTO_V2,
            "its `hello` speaks its manifest's proto"
        );
        assert_eq!(config.exec, tmp.path().join("@examples/web_ui/web_ui"));
        // …and the same settings, typed, are what a v2 config's checker reads.
        let schema = plugins.lang_schemas();
        let typed = schema["@examples/web_ui"].config.as_ref().expect("typed");
        assert_eq!(typed.names(), ["port", "allow", "refresh", "title"]);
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
        // A proto 1 one there too: its kinds and commands carry the name it is installed
        // under, which is what `update`'s holder check and `run_plugin` look them up by.
        plant(tmp.path(), "@local/linear", &linear_manifest());
        // A flat proto 1 plugin placed before `@local` existed.
        plant(tmp.path(), "webui", &companion_manifest());
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        assert_eq!(
            plugins.installed_names(),
            ["@local/kanban", "@local/linear", "webui"]
        );
        assert_eq!(
            plugins.trigger("linear").map(|k| k.plugin.as_str()),
            Some("@local/linear")
        );
        assert_eq!(
            plugins
                .installed_by_name("webui")
                .and_then(|p| p.config.as_ref())
                .map(|c| c.plugin.as_str()),
            Some("webui")
        );
        let lang: Vec<String> = plugins
            .lang_installed()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(lang, ["@local/kanban", "@local/linear", "@local/webui"]);
        // …and every name `lang_installed` gives resolves back through the install-name
        // lookup, the flat directory included; its directory name is the v1 lookup's alone.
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
        // Only the proto 2 plugin has a schema for a v2 config.
        assert_eq!(
            plugins.lang_schemas().keys().collect::<Vec<_>>(),
            ["@local/kanban"]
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

    #[test]
    fn a_proto_skew_is_a_named_fault() {
        // Both integers, so an operator can tell "upgrade afkd" from "upgrade the plugin".
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "linear",
            &linear_manifest().replace("proto = 1", "proto = 3"),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(plugins.is_empty());
        assert_eq!(
            one_problem(&faults),
            "declares plugin protocol 3; this afkd speaks 1 and 2"
        );
    }

    #[test]
    fn a_manifest_naming_a_builtin_trigger_kind_is_refused() {
        // A config that means `trigger interval` must never silently get someone else's.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "linear",
            &linear_manifest().replace("kind = \"linear\"", "kind = \"interval\""),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(plugins.trigger("interval").is_none());
        assert_eq!(
            one_problem(&faults),
            "declares trigger kind `interval`, which is built in"
        );
    }

    #[test]
    fn a_manifest_naming_a_builtin_worker_kind_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "linear",
            &linear_manifest().replace("kind = \"linear-bot\"", "kind = \"claude\""),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(plugins.worker("claude").is_none());
        assert_eq!(
            one_problem(&faults),
            "declares worker kind `claude`, which is built in"
        );
        assert!(
            plugins.trigger("linear").is_none(),
            "a manifest is all-or-nothing: its good half must not land either"
        );
    }

    #[test]
    fn two_plugins_declaring_one_kind_are_refused() {
        // Same hazard as a built-in collision — a config whose meaning depends on what is
        // installed — so the same answer, and the message names the plugin that won.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "linear", &linear_manifest());
        plant(
            tmp.path(),
            "zed",
            &linear_manifest()
                .replace("name = \"linear\"", "name = \"zed\"")
                .replace("kind = \"linear-bot\"", "kind = \"zed-bot\""),
        );
        let (plugins, faults) = load(tmp.path());
        assert_eq!(
            one_problem(&faults),
            "declares trigger kind `linear`, which plugin `linear` already provides"
        );
        assert_eq!(
            plugins.trigger("linear").map(|d| d.plugin.as_str()),
            Some("linear"),
            "the first loaded keeps the kind — discovery walks in sorted order"
        );
    }

    #[test]
    fn a_required_or_duration_key_outside_settings_is_refused() {
        // Three keys, one rule. `repeatable` is the sharp one: a repeatable key outside
        // `allowed` trips `reject_unknown`'s own subset `debug_assert` at the first config
        // that used the kind, so refusing here is what keeps that assert unreachable.
        for (label, line) in [
            ("required", "required = [\"api_key\", \"team\", \"secret\"]"),
            ("repeatable", "repeatable = [\"secret\"]"),
            ("durations", "durations = [\"secret\"]"),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let body = match label {
                "required" => linear_manifest().replace("required = [\"api_key\", \"team\"]", line),
                "repeatable" => linear_manifest().replace("repeatable = [\"label\"]", line),
                _ => linear_manifest().replace("durations = [\"poll_interval\"]", line),
            };
            plant(tmp.path(), "linear", &body);
            let (plugins, faults) = load(tmp.path());
            assert!(plugins.is_empty(), "{label}: the manifest must not load");
            assert_eq!(
                one_problem(&faults),
                format!(
                    "declares trigger kind `linear` with `{label}` key `secret`, \
                     which is not one of its `settings`"
                )
            );
        }
    }

    #[test]
    fn a_block_path_that_does_not_resolve_is_refused() {
        // A `[[block]]` names a level a config could actually write, so every segment has
        // to land: the first in the kind's own `settings`, each later one in the
        // `settings` of the block declaring its parent. A path that resolves nowhere is a
        // table no config can reach — the `stray_setting` rule, one level down.
        for (case, from, to, problem) in [
            (
                "a first segment outside the kind's settings",
                "path = \"on_done\"\nsettings = [\"add_label\", \"comment\", \"move_to\"]",
                "path = \"on_dane\"\nsettings = [\"add_label\", \"comment\", \"move_to\"]",
                "`[[block]]` path `on_dane`, whose segment `on_dane` is not one of its \
                 `settings`",
            ),
            (
                "a second segment outside its parent block's settings",
                "path = \"on_done.move_to\"",
                "path = \"on_done.move_two\"",
                "`[[block]]` path `on_done.move_two`, whose segment `move_two` is not one \
                 of the `settings` of `[[block]]` path `on_done`",
            ),
            (
                // `label` IS one of the kind's settings, so the first segment resolves —
                // what is missing is a `[[block]]` to hang the second one off.
                "a parent path with no table of its own",
                "path = \"on_done.move_to\"",
                "path = \"label.at\"",
                "`[[block]]` path `label.at`, whose parent path `label` has no `[[block]]`",
            ),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            plant(tmp.path(), "linear", &linear_manifest().replace(from, to));
            let (plugins, faults) = load(tmp.path());
            assert!(plugins.is_empty(), "{case}: the manifest must not load");
            assert_eq!(
                one_problem(&faults),
                format!("declares trigger kind `linear` with {problem}"),
                "{case}"
            );
        }
    }

    #[test]
    fn two_block_tables_for_one_path_are_refused() {
        // One vocabulary per path. A silent last-wins here would be exactly the
        // cardinality hole the nested declaration exists to close, one layer up.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "linear",
            &linear_manifest().replace(
                "[[trigger.block]]\npath = \"on_done.move_to\"\nsettings = [\"at\"]",
                "[[trigger.block]]\npath = \"on_done\"\nsettings = [\"comment\"]",
            ),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(plugins.is_empty(), "the manifest must not load");
        assert_eq!(
            one_problem(&faults),
            "declares trigger kind `linear` with two `[[block]]` tables for path `on_done`"
        );
    }

    #[test]
    fn a_block_required_or_repeatable_key_outside_its_settings_is_refused() {
        // `stray_setting`'s rule, applied to a block's own lists — and `repeatable` is the
        // sharp one here for the same reason it is at the top level: a repeatable key
        // outside `allowed` trips `reject_unknown`'s subset `debug_assert` at the first
        // config that wrote the block.
        for (label, line) in [
            ("required", "required = [\"secret\"]"),
            ("repeatable", "repeatable = [\"secret\"]"),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let body = match label {
                "required" => linear_manifest().replace("required = [\"comment\"]", line),
                _ => linear_manifest().replace("repeatable = [\"add_label\"]", line),
            };
            plant(tmp.path(), "linear", &body);
            let (plugins, faults) = load(tmp.path());
            assert!(plugins.is_empty(), "{label}: the manifest must not load");
            assert_eq!(
                one_problem(&faults),
                format!(
                    "declares trigger kind `linear` with `[[block]]` path `on_done` \
                     carrying `{label}` key `secret`, which is not one of its `settings`"
                )
            );
        }
    }

    /// [`linear_manifest`] with `trigger` appended to its `[[trigger]]` table and `worker`
    /// to its `[[worker]]` one.
    fn presented_manifest(trigger: &str, worker: &str) -> String {
        linear_manifest()
            .replacen(
                "durations = [\"poll_interval\"]\n",
                &format!("durations = [\"poll_interval\"]\n{trigger}"),
                1,
            )
            .replacen(
                "durations = [\"think_time\"]\n",
                &format!("durations = [\"think_time\"]\n{worker}"),
                1,
            )
    }

    #[test]
    fn a_trigger_kinds_presentation_keys_lower_onto_its_record() {
        // `run_kind`, `display_name` and `info_keys` ride the trigger kind's record as
        // written, each `info_keys` entry resolved against `repeatable` once, here — and a
        // manifest naming none of them lowers to none.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "linear",
            &presented_manifest(
                "run_kind = \"ticket\"\ndisplay_name = \"Linear — 東京\"\n\
                 info_keys = [\"team\", \"label\", \"poll_interval\"]\n",
                "",
            ),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        let trigger = plugins.trigger("linear").expect("the trigger kind");
        assert_eq!(trigger.run_kind.as_deref(), Some("ticket"));
        assert_eq!(trigger.display_name.as_deref(), Some("Linear — 東京"));
        assert_eq!(
            trigger.info_keys,
            [
                ("team".to_string(), false),
                ("label".to_string(), true),
                ("poll_interval".to_string(), false),
            ]
        );
        let worker = plugins.worker("linear-bot").expect("the worker kind");
        assert_eq!(
            (
                worker.run_kind.as_ref(),
                worker.display_name.as_ref(),
                worker.info_keys.len()
            ),
            (None, None, 0)
        );

        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "linear", &linear_manifest());
        let (plugins, _) = load(tmp.path());
        let bare = plugins.trigger("linear").expect("the trigger kind");
        assert_eq!(
            (
                bare.run_kind.as_ref(),
                bare.display_name.as_ref(),
                bare.info_keys.len()
            ),
            (None, None, 0)
        );
    }

    #[test]
    fn a_bad_presentation_key_is_refused() {
        // Each rule is a one-line manifest fault naming the kind: the three keys are a
        // trigger's alone, `run_kind` is a run-id component, `display_name` is one
        // printable dashboard cell, and `info_keys` names each of its `settings` once.
        let long = "t".repeat(33);
        let wide = "東".repeat(17);
        let cases: Vec<(String, String, String)> = vec![
            (
                String::new(),
                "run_kind = \"job\"\n".to_string(),
                "declares worker kind `linear-bot` with `run_kind`, which only a trigger kind \
                 carries"
                    .to_string(),
            ),
            (
                String::new(),
                "display_name = \"Bot\"\n".to_string(),
                "declares worker kind `linear-bot` with `display_name`, which only a trigger \
                 kind carries"
                    .to_string(),
            ),
            (
                String::new(),
                "info_keys = [\"model\"]\n".to_string(),
                "declares worker kind `linear-bot` with `info_keys`, which only a trigger kind \
                 carries"
                    .to_string(),
            ),
            (
                "run_kind = \"\"\n".to_string(),
                String::new(),
                "declares trigger kind `linear` with a `run_kind` that is empty or longer than \
                 32 characters"
                    .to_string(),
            ),
            (
                format!("run_kind = \"{long}\"\n"),
                String::new(),
                "declares trigger kind `linear` with a `run_kind` that is empty or longer than \
                 32 characters"
                    .to_string(),
            ),
            (
                "run_kind = \"my/ticket\"\n".to_string(),
                String::new(),
                "declares trigger kind `linear` with `run_kind` `my/ticket`, which is not a \
                 run-id component (`A-Z a-z 0-9 . _ -`)"
                    .to_string(),
            ),
            (
                "display_name = \"   \"\n".to_string(),
                String::new(),
                "declares trigger kind `linear` with a blank `display_name`".to_string(),
            ),
            (
                "display_name = \"Line\\nar\"\n".to_string(),
                String::new(),
                "declares trigger kind `linear` with `display_name` `Line\\nar`, which carries \
                 a control character"
                    .to_string(),
            ),
            (
                format!("display_name = \"{wide}\"\n"),
                String::new(),
                format!(
                    "declares trigger kind `linear` with `display_name` `{wide}`, which is \
                     wider than 32 columns"
                ),
            ),
            (
                "info_keys = [\"team\", \"secret\"]\n".to_string(),
                String::new(),
                "declares trigger kind `linear` with `info_keys` key `secret`, which is not \
                 one of its `settings`"
                    .to_string(),
            ),
            (
                "info_keys = [\"team\", \"label\", \"team\"]\n".to_string(),
                String::new(),
                "declares trigger kind `linear` with `info_keys` key `team` listed twice"
                    .to_string(),
            ),
        ];
        for (trigger, worker, expected) in cases {
            let tmp = tempfile::tempdir().expect("tempdir");
            plant(tmp.path(), "linear", &presented_manifest(&trigger, &worker));
            let (plugins, faults) = load(tmp.path());
            assert!(plugins.is_empty(), "{expected}: the manifest must not load");
            assert_eq!(one_problem(&faults), expected);
        }
    }

    #[test]
    fn a_block_table_with_an_empty_path_is_refused() {
        // There is no level an empty path could govern — and the root is the kind's own
        // three lists, never a `[[block]]`.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "linear",
            &linear_manifest().replace("path = \"on_done\"\n", "path = \"  \"\n"),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(plugins.is_empty(), "the manifest must not load");
        assert_eq!(
            one_problem(&faults),
            "declares trigger kind `linear` with a `[[block]]` carrying an empty `path`"
        );
    }

    #[test]
    fn block_tables_are_order_free() {
        // The positive control for the two-pass resolver, and the whole reason the paths
        // are dotted rather than TOML-nested: `on_done.move_to` declared ABOVE `on_done`
        // loads clean and resolves to the same two levels.
        let tmp = tempfile::tempdir().expect("tempdir");
        let manifest = linear_manifest();
        let deep = "[[trigger.block]]\npath = \"on_done.move_to\"\nsettings = [\"at\"]\n";
        let shallow = "[[trigger.block]]\npath = \"on_done\"\nsettings = \
                       [\"add_label\", \"comment\", \"move_to\"]\nrequired = \
                       [\"comment\"]\nrepeatable = [\"add_label\"]\n";
        assert!(
            manifest.contains(deep) && manifest.contains(shallow),
            "the fixture's two block tables moved; this test swaps them"
        );
        let swapped = manifest
            .replace(shallow, "\u{0}")
            .replace(deep, shallow)
            .replace("\u{0}", deep);
        plant(tmp.path(), "linear", &swapped);
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        let trigger = plugins.trigger("linear").expect("the kind resolves");
        assert_eq!(
            trigger
                .vocab_at("on_done")
                .expect("the shallow path resolves")
                .allowed(),
            ["add_label", "comment", "move_to"]
        );
        assert_eq!(
            trigger
                .vocab_at("on_done.move_to")
                .expect("the deep path resolves")
                .allowed(),
            ["at"]
        );
    }

    #[test]
    fn a_companion_config_block_table_is_held_to_the_same_rules() {
        // `[[config.block]]` exists and goes through the same resolver a kind's does —
        // one nested vocabulary for both shapes, with only the prefix differing.
        let nested = "\n[[config.block]]\npath = \"tls\"\nsettings = [\"cert\", \"key\"]\n";

        let tmp = tempfile::tempdir().expect("tempdir");
        let good = companion_manifest()
            .replace(
                "settings = [\"port\", \"log_lines\", \"refresh\", \"allow\"]",
                "settings = [\"port\", \"log_lines\", \"refresh\", \"allow\", \"tls\"]",
            )
            .to_string()
            + nested;
        plant(tmp.path(), "webui", &good);
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        let decl = plugins.installed()[0]
            .config
            .as_ref()
            .expect("the companion carries its vocabulary");
        assert_eq!(
            decl.vocab_at("tls")
                .expect("the declared block resolves")
                .allowed(),
            ["cert", "key"]
        );

        // …and the same table with a path outside `settings` is the same class of fault,
        // worded with the `[config]` prefix rather than a kind's.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "webui", &(companion_manifest() + nested));
        let (plugins, faults) = load(tmp.path());
        assert!(plugins.is_empty(), "the manifest must not load");
        assert_eq!(
            one_problem(&faults),
            "declares `[config]` with `[[block]]` path `tls`, whose segment `tls` is not \
             one of its `settings`"
        );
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
            &linear_manifest().replace("name = \"linear\"", "name = \"@testplugs/linear\""),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");

        let installed = plugins
            .installed_by_name("@testplugs/linear")
            .expect("the scoped name resolves");
        assert_eq!(installed.version, "0.3.1");
        assert_eq!(installed.shape, Shape::Provider);
        assert_eq!(installed.dir, tmp.path().join("@testplugs").join("linear"));
        // A scope is provenance and nothing else: the kind vocabulary is unscoped, so the
        // config still writes `trigger linear`.
        let trigger = plugins.trigger("linear").expect("the kind resolves");
        assert_eq!(trigger.plugin, "@testplugs/linear");
        assert_eq!(
            trigger.root().allowed(),
            ["api_key", "team", "poll_interval", "label", "on_done"]
        );
        assert_eq!(
            trigger.requires,
            vec![HostRequirement::Executable {
                program: "linear-cli".to_string(),
                probe_args: vec!["--version".to_string()],
            }]
        );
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
            &linear_manifest().replace("name = \"linear\"", "name = \"@testplugs/linear\""),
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
            plugins.installed_by_name("@testplugs/linear").is_some(),
            "the scope's good plugin still loads: {:?}",
            plugins.installed_names()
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
            assert!(
                plugins.is_empty(),
                "{path}: {:?}",
                plugins.installed_names()
            );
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
        assert!(plugins.is_empty(), "{:?}", plugins.installed_names());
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
        plant(tmp.path(), "aa-broken", "this is not toml at all {{{");
        plant(
            tmp.path(),
            "bb-skewed",
            &linear_manifest()
                .replace("name = \"linear\"", "name = \"bb-skewed\"")
                .replace("proto = 1", "proto = 9"),
        );
        plant(
            tmp.path(),
            "cc-shadow",
            &linear_manifest()
                .replace("name = \"linear\"", "name = \"cc-shadow\"")
                .replace("kind = \"linear\"", "kind = \"webhook\""),
        );
        plant(tmp.path(), "linear", &linear_manifest());
        let (plugins, faults) = load(tmp.path());
        assert_eq!(faults.len(), 3, "{faults:?}");
        assert!(plugins.trigger("linear").is_some());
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
        assert_eq!(paths, ["aa-broken", "bb-skewed", "cc-shadow"]);
    }

    #[test]
    fn a_manifest_with_unknown_fields_still_loads() {
        // ADR-0082 §6: unknown fields on a known message are ignored, so `proto` stays the
        // one version gate and a newer plugin's extra key is not read as a skew.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "linear",
            &format!(
                "{}\nhomepage = \"https://example.invalid\"\n[[trigger]]\nkind = \"linear-pr\"\n\
                 settings = [\"repo\"]\nfuture_knob = true\n",
                linear_manifest()
            ),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        assert!(plugins.trigger("linear-pr").is_some());
    }

    #[test]
    fn a_companion_manifest_contributes_no_kinds_but_is_listed() {
        // The other two shapes provide no kinds: listed, and contributing nothing to the
        // registry — a companion is run by the daemon, not resolved through a config kind.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "webui", &companion_manifest());
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        assert_eq!(plugins.installed()[0].shape, Shape::Companion);
        assert_eq!(plugins.installed()[0].shape.to_string(), "companion");
        assert!(plugins.installed()[0].kinds.is_empty());
        assert_eq!(plugins.trigger_kinds().count(), 0);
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

    /// A companion declares its own settings vocabulary in `[config]`, and the four
    /// keys read back through the **same** accessors a provider's kind does.
    #[test]
    fn a_companion_declares_its_settings_vocabulary_in_config() {
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "webui", &companion_manifest());
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        let decl = plugins.installed()[0]
            .config
            .as_ref()
            .expect("a companion carries its vocabulary");
        assert_eq!(
            decl.root().allowed(),
            ["port", "log_lines", "refresh", "allow"]
        );
        assert_eq!(decl.root().required().collect::<Vec<_>>(), ["port"]);
        assert_eq!(decl.root().repeatable(), ["allow"]);
        assert_eq!(decl.durations, ["refresh"]);
        // The companion is named rather than kinded, so every fault about its block says
        // which plugin it is about.
        assert_eq!(decl.plugin, "webui");
        assert_eq!(decl.kind, "webui");
        // The resolved program, joined onto the plugin's own directory and never run.
        assert_eq!(decl.exec, tmp.path().join("webui").join("webui"));
        // A companion declares no host requirements — `[config]` has no `requires` twin.
        assert!(decl.requires.is_empty());
    }

    /// A `[config]` table on either non-companion shape is refused, each naming the shape
    /// it actually is — the shape-conditional `exec` rule's twin.
    #[test]
    fn a_config_table_on_a_provider_or_a_conf_pack_is_refused() {
        for (shape, body) in [
            ("provider", linear_manifest()),
            (
                "conf-pack",
                "name = \"notes\"\nversion = \"1.2.0\"\nproto = 1\nshape = \"conf-pack\"\n\
                 source = \"https://github.com/example/afkd-notes\"\n"
                    .to_string(),
            ),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dir = match shape {
                "provider" => "linear",
                _ => "notes",
            };
            plant(
                tmp.path(),
                dir,
                &format!("{body}\n[config]\nsettings = [\"port\"]\n"),
            );
            let (plugins, faults) = load(tmp.path());
            let problem = one_problem(&faults);
            assert_eq!(
                problem,
                format!(
                    "declares a `[config]` table, but its shape is `{shape}`; only a \
                     `companion` is configured by a `plugin` block"
                ),
                "{shape}"
            );
            assert!(
                plugins.is_empty(),
                "{shape}: the manifest contributes nothing"
            );
        }
    }

    /// A `repeatable` (or `required`, or `durations`) key outside `settings` is a **load
    /// fault**, not a `debug_assert` at the first config that used the plugin — the same
    /// rule, through the same helper, a kind's table is held to.
    #[test]
    fn a_stray_config_key_outside_settings_is_refused_rather_than_debug_asserted() {
        for (label, line) in [
            ("required", "required = [\"prot\"]"),
            ("repeatable", "repeatable = [\"alow\"]"),
            ("durations", "durations = [\"refrsh\"]"),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            plant(
                tmp.path(),
                "webui",
                &format!(
                    "name = \"webui\"\nversion = \"0.1.0\"\nproto = 1\n\
                     shape = \"companion\"\nsource = \"/srv/webui\"\nexec = \"webui\"\n\
                     \n[config]\nsettings = [\"port\"]\n{line}\n"
                ),
            );
            let (plugins, faults) = load(tmp.path());
            let problem = one_problem(&faults);
            assert!(
                problem.starts_with(&format!("declares `[config]` with `{label}` key `")),
                "{label}: {problem}"
            );
            assert!(
                problem.ends_with("which is not one of its `settings`"),
                "{label}: {problem}"
            );
            // The point of refusing at load: the plugin contributes nothing, so
            // `reject_unknown`'s own subset `debug_assert` is never reached.
            assert!(plugins.is_empty(), "{label}");
        }
    }

    /// A companion without a `[config]` table takes **no** settings: it still carries a
    /// vocabulary (four empty lists), so only an empty `plugin` block passes.
    ///
    /// It also pins the invariant the block check reads: `config.is_some()` **iff** the
    /// shape is `Companion`, across all three shapes.
    #[test]
    fn a_companion_without_a_config_table_takes_an_empty_block() {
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
        plant(
            tmp.path(),
            "notes",
            "name = \"notes\"\nversion = \"1.2.0\"\nproto = 1\nshape = \"conf-pack\"\n\
             source = \"https://github.com/example/afkd-notes\"\n",
        );
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        for installed in plugins.installed() {
            assert_eq!(
                installed.config.is_some(),
                installed.shape == Shape::Companion,
                "`config` is Some iff the shape is a companion: {installed:?}"
            );
        }
        let decl = plugins
            .installed_by_name("webui")
            .and_then(|p| p.config.as_ref())
            .expect("a table-less companion still carries a vocabulary");
        assert!(
            decl.root().allowed().is_empty(),
            "{:?}",
            decl.root().allowed()
        );
        assert_eq!(decl.root().required().count(), 0);
        assert!(decl.root().repeatable().is_empty());
        assert!(decl.durations.is_empty());
    }

    /// The two name accessors the `plugin` block check resolves through: **byte-exact**,
    /// because a plugin name is a directory name.
    #[test]
    fn installed_lookup_is_byte_exact_and_lists_every_name() {
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(tmp.path(), "webui", &companion_manifest());
        plant(tmp.path(), "linear", &linear_manifest());
        let (plugins, faults) = load(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        assert!(plugins.installed_by_name("webui").is_some());
        assert!(
            plugins.installed_by_name("WebUI").is_none(),
            "a plugin name is a directory name, so it never case-folds"
        );
        assert!(plugins.installed_by_name("nosuch").is_none());
        // Discovery (sorted-directory) order, so the hint's candidate set is stable.
        assert_eq!(plugins.installed_names(), ["linear", "webui"]);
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
                .installed_by_name(name)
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
                .installed_by_name("linear")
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
            &linear_manifest().replace("proto = 1", "proto = 3"),
        );
        plant_skill(tmp.path(), "linear", "triage", &skill_body("triage"));

        let (plugins, faults) = load(tmp.path());
        assert_eq!(
            one_problem(&faults),
            "declares plugin protocol 3; this afkd speaks 1 and 2"
        );
        assert!(plugins.installed_by_name("linear").is_none());
        assert!(
            plugins.skill_names().is_empty() && plugins.skill_roots().is_empty(),
            "a refused plugin supplies nothing a config can name"
        );
    }

    #[test]
    fn a_non_provider_shape_may_not_declare_kinds() {
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "web",
            &linear_manifest()
                .replace("name = \"linear\"", "name = \"web\"")
                .replace("shape = \"provider\"", "shape = \"companion\""),
        );
        let (plugins, faults) = load(tmp.path());
        assert!(plugins.is_empty());
        assert_eq!(
            one_problem(&faults),
            "declares kinds, but its shape is `companion`; only a `provider` provides kinds"
        );
    }

    /// A realistic **conf-pack** manifest: no `exec`, no `build`, no kinds — the whole
    /// payload is the `.conf` fragments beside it — with a comment and a tolerated unknown
    /// field, the way a real pack would ship one.
    fn notes_pack_manifest() -> String {
        r#"# afkd-notes — a working recipe for a note-taking board.
name = "notes"
version = "1.2.0"
proto = 1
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
        assert_eq!(plugins.trigger_kinds().count(), 0);
        assert_eq!(plugins.worker_kinds().count(), 0);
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
        // `exec` parses at all. Both roles, because a pack could declare either.
        for role in ["trigger", "worker"] {
            let tmp = tempfile::tempdir().expect("tempdir");
            plant(
                tmp.path(),
                "notes",
                &format!(
                    "{}\n[[{role}]]\nkind = \"notes\"\nsettings = [\"board\"]\n",
                    notes_pack_manifest()
                ),
            );
            let (plugins, faults) = load(tmp.path());
            assert!(plugins.is_empty(), "{role}: the manifest must not load");
            assert_eq!(
                one_problem(&faults),
                "declares kinds, but its shape is `conf-pack`; only a `provider` provides kinds"
            );
            assert!(
                plugins.trigger("notes").is_none() && plugins.worker("notes").is_none(),
                "{role}: the refused kind must not reach either vocabulary"
            );
        }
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
                    "name = \"{dir}\"\nversion = \"1.0.0\"\nproto = 1\nshape = \"{shape}\"\n\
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
        // The adversarial fixture: a CJK name (two terminal cells per glyph), a 40-column
        // name, a plugin supplying nothing at all, a multi-kind row, a row mixing kinds
        // with a skill, and a conf-pack whose only supply is skills. Padding by `len()`
        // rather than by terminal cells shears every column right of the CJK row — which a
        // `foo`/`bar` fixture would never catch.
        let tmp = tempfile::tempdir().expect("tempdir");
        plant(
            tmp.path(),
            "媒体",
            &linear_manifest()
                .replace("name = \"linear\"", "name = \"媒体\"")
                .replace("kind = \"linear\"", "kind = \"媒体-cards\"")
                .replace("kind = \"linear-bot\"", "kind = \"媒体-bot\""),
        );
        let long = "afkd-plugin-with-a-very-long-name-here-x";
        assert_eq!(long.len(), 40);
        plant(
            tmp.path(),
            long,
            &linear_manifest()
                .replace("name = \"linear\"", &format!("name = \"{long}\""))
                .replace("kind = \"linear\"", "kind = \"long-cards\"")
                .replace("kind = \"linear-bot\"", "kind = \"long-bot\""),
        );
        plant(
            tmp.path(),
            "web",
            "name = \"web\"\nversion = \"1.0.0\"\nproto = 1\nshape = \"companion\"\n\
             source = \"/home/u/src/afkd-web\"\nexec = \"afkd-web\"\n",
        );
        // A skill beside the kinds, on the row whose glyphs are two cells wide: the cell
        // is one string, so a mis-measured skill shears the SOURCE column after it.
        plant_skill(tmp.path(), "媒体", "媒体-tour", &skill_body("媒体-tour"));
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
                "trigger long-cards, worker long-bot",
                "https://github.com/example/afkd-linear",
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
            [
                "媒体",
                "0.3.1",
                "provider",
                "trigger 媒体-cards, worker 媒体-bot, skill 媒体-tour",
                "https://github.com/example/afkd-linear",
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
                .any(|l| l.contains("trigger 媒体-cards, worker 媒体-bot, skill 媒体-tour")),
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
                .replace("name = \"linear\"", "name = \"zed\"")
                .replace("proto = 1", "proto = 7"),
        );
        let (plugins, faults) = load(tmp.path());
        let report = render_plugins(&plugins, &faults);
        assert_eq!(report.lines[0], "afkd: 1 plugin installed");
        assert_eq!(
            report.faults,
            vec![format!(
                "{}: declares plugin protocol 7; this afkd speaks 1 and 2",
                tmp.path().join("zed").join(MANIFEST_FILENAME).display()
            )]
        );
    }
}
