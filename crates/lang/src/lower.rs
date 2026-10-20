//!
//! The declarative half maps onto today's types key for key, spelled the way v1's
//! grammar spells the same config, so the providers read a lowered settings tree exactly
//! as they read a parsed one: a list of one item is a scalar and of more a list, a
//! duration is its largest whole unit (`30m`), and a jitter range is `lo..hi`. Code
//! (proc bodies and the service slots) is carried whole as [`ir::Code`], which
//! the engine's v2 evaluator runs. [`lower_top`] lowers the client's `top.afkd` (§17.2) the
//! same way, onto the client's [`TopSetting`] and [`Keymap`].
//!
//! Decisions the spec leaves to the lowering:
//! - **Identities are names.** A definition is named by its v2 identity (`afkd.develop`,
//!   or bare in `package main`), and its namespace, a service's dashboard group, is its
//!   package, or empty for `main`.
//! - **Only what was written** goes into a trigger's, agent's or sandbox's settings
//!   tree, in source order, as v1 keeps it; its provider owns the defaults. A typed
//!   field of the model takes the §12.1 or §9.1 default when absent.
//! - **An empty slot is no code**: a service slot or trigger hook with no statements
//!   lowers to `None`, so it mints no run and the service's `sandbox` wraps nothing. A
//!   proc keeps its code, because a call needs it.
//! - **A trigger hook slot** (`on_claim`, `on_done`, …) is a [`TriggerHook`] on the
//!   service, not a trigger setting. A slot afkd runs at no moment (a manifest may declare
//!   any name) is an error here rather than a body that silently never runs.
//! - **A plugin kind is spelled `<install>.<kind>`** (`@acme/kanban.card`): the key the
//!   app registers it under, unambiguous across plugins sharing a leaf and never a v1
//!   kind's spelling.
//! - **A value the late binder would misread** is an error: text holding `@{run:`
//!   literally.
//! - **Every sandbox binds the run's scratch dir** read-write (§10.1): its policy gets the
//!   `@{run:scratch_dir}` bind the runtime late-binds, after what was written, so a
//!   service's sandbox and a `with sandbox(…)` alike reach `$AFKD_SCRATCH_DIR`.
//! - **`session`** lowers to the key a worker keeps its conversation under (§9.4): none
//!   for `none`, the claimed item's thread (`@{run:thread}`) for `per_claim`, and the
//!   one key `shared` for `shared`, which the worker scopes by service and agent.
//! - **Claude's spellings** are the one vendor table: `allow`/`deny` become
//!   `allowed_tools`/`disallowed_tools`, and a `permission_mode` word its camelCase
//!   (§20.2). It is scoped to worker kind `claude`, the only place config names it.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::ir::{self, Kind};
use crate::keymap::{lower_keymap, Keymap};
use crate::model::{
    instance_name, Agent, BindSetting, Config, EnvBinding, KeysSetting, PluginConfig, PoolSpec,
    Queue, QueuePriority, QueueRef, RunsDirSetting, Sandbox, Service, TopSetting, Trigger,
    TriggerHook, Workflow, DEFAULT_ICON, ENV_INSTANCE, HOOK_SLOTS,
};
use crate::report::Finding;
use crate::settings::{SettingsEntry, SettingsTree, SettingsValue};
use crate::Value;

/// A checked v2 program that today's model cannot hold, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LowerError {
    /// The file the construct is written in.
    pub file: PathBuf,
    /// Its line.
    pub line: usize,
    /// What cannot be lowered.
    pub message: String,
}

impl fmt::Display for LowerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.file.display(), self.line, self.message)
    }
}

impl std::error::Error for LowerError {}

/// A lowered definition paired with the file it is written in, so a fault the lowering
/// or the keymap finds in it names that file. [`Service`] and [`KeysSetting`] are public
/// model types built in fixtures across the workspace; `Located` carries the file beside
/// them rather than as a field of theirs.
pub(crate) struct Located<T> {
    /// The file the definition is written in.
    // Read by the keymap lowering only, which the wasm build never reaches (keymap.rs).
    #[cfg_attr(target_family = "wasm", expect(dead_code))]
    pub file: PathBuf,
    /// The lowered definition.
    pub item: T,
}

/// The opening of a run reference, which lowered text must not hold literally.
const RUN_REF: &str = "@{run:";

/// The run's scratch dir, which the runtime binds into every sandbox (§10.1).
const SCRATCH_BIND: &str = "@{run:scratch_dir}";

/// The key a `per_claim` session is kept under: the claimed item's thread (§9.4).
const CLAIM_SESSION: &str = "@{run:thread}";

/// Claude's v1 key names for v2's (§20.2).
const CLAUDE_KEYS: [(&str, &str); 2] = [("allow", "allowed_tools"), ("deny", "disallowed_tools")];

/// Claude's `permission_mode` spellings for v2's words; `auto`, `manual` and `plan` are
/// the same in both. No other claude key takes these words, so the table applies to
/// every enum word of a claude agent.
const CLAUDE_PERMISSION_MODES: [(&str, &str); 3] = [
    ("accept_edits", "acceptEdits"),
    ("bypass_permissions", "bypassPermissions"),
    ("dont_ask", "dontAsk"),
];

/// Trigger keys v1 spells differently, by kind (§20.2).
const TRIGGER_KEYS: [(&str, &str, &str); 2] =
    [("fswatch", "match", "glob"), ("webhook", "secret", "id")];

/// The v1 spelling the lowering gives `key`, a v2 setting of a `kind` trigger (§20.2).
fn v1_trigger_key<'a>(kind: &str, key: &'a str) -> &'a str {
    TRIGGER_KEYS
        .iter()
        .find(|(k, v2, _)| *k == kind && *v2 == key)
        .map_or(key, |(_, _, v1)| v1)
}

/// The v2 spelling of `key`, a lowered setting of a `kind` trigger: the inverse of
/// [`v1_trigger_key`], the lowering's rename (§20.2), so a surface showing a lowered
/// trigger spells its keys the way the config wrote them (`glob` reads `match`). A key both
/// languages spell alike is `key`.
pub fn v2_trigger_key<'a>(kind: &str, key: &'a str) -> &'a str {
    TRIGGER_KEYS
        .iter()
        .find(|(k, _, v1)| *k == kind && *v1 == key)
        .map_or(key, |(_, v2, _)| v2)
}

/// The worker settings afkd types on [`Agent`] rather than leaving to the provider.
const AGENT_TYPED: [&str; 2] = ["timeout", "skills"];

/// An agent's deadline when it names none (§9.1).
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// A service's `instances` operand as written (ADR-0047): a whole number, or the word
/// `auto`.
///
/// The two spellings share one naming scheme ([`crate::model::instance_name`]) and
/// differ only in *when* the copies exist: a `Fixed(n)` expands into n whole services at
/// load, while `Auto` yields copy 0 alone and leaves the growing and retiring to the
/// app's pool controller.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RawInstances {
    /// `instances N`: exactly N copies, materialized at load. The checker holds the count
    /// to `1..=MAX_INSTANCES`.
    Fixed(usize),
    /// `instances auto`: the elastic pool.
    Auto,
}

/// The two env vars baked onto each expanded instance copy's `env` baseline
/// (ADR-0047 decision #5), following the `AFKD_*` naming convention. `AFKD_INSTANCE`
/// is the 0-based index matching the visible `.<i>` name suffix; `AFKD_INSTANCE_COUNT`
/// is the total count.
const ENV_INSTANCE_COUNT: &str = "AFKD_INSTANCE_COUNT";

/// Lowers `program`, which `crate::build` built, onto the runtime model. `Err`
/// holds every construct the model cannot hold, not only the first.
pub fn lower(program: &ir::Program) -> Result<Config, Vec<LowerError>> {
    let mut lowering = Lowering::default();
    let reserved: Vec<String> = crate::schema::service_reserved()
        .names()
        .into_iter()
        .map(str::to_string)
        .collect();
    let mut services = Vec::new();
    let mut instances = HashMap::new();
    for service in &program.services {
        if let Some((service, sizing)) = lowering.service(service, &reserved) {
            instances.insert(service.item.name.clone(), sizing);
            services.push(service);
        }
    }
    let (runs_dir, bind) = match &program.daemon {
        Some(daemon) => lowering.daemon(daemon),
        None => (None, None),
    };
    let config = Config {
        workflows: program.procs.iter().map(lower_proc).collect(),
        services: expand_instances(services, &instances),
        agents: program
            .agents
            .iter()
            .map(|agent| lowering.agent(agent))
            .collect(),
        sandboxes: program
            .sandboxes
            .iter()
            .enumerate()
            .map(|(order, sandbox)| lowering.sandbox(sandbox, order))
            .collect(),
        queues: program
            .queues
            .iter()
            .enumerate()
            .map(|(order, queue)| lowering.queue(queue, order))
            .collect(),
        companions: program.companions.iter().map(lower_plugin_config).collect(),
        provider_configs: program
            .provider_configs
            .iter()
            .map(lower_plugin_config)
            .collect(),
        runs_dir,
        bind,
        ..Config::default()
    };
    if lowering.errors.is_empty() {
        Ok(config)
    } else {
        Err(lowering.errors)
    }
}

/// Materialize each lowered service into its `instances` copies (ADR-0047) — the
/// final transformation on the clean-config path, after all validation ran over the
/// single authored block.
///
/// `Fixed(1)` (or absent, the default) pushes the service unchanged, under its bare
/// name; `Fixed(N >= 2)` pushes N byte-identical copies named by [`instance_name`] —
/// `base.0, base.1 … base.(N-1)` (lang-v2 §12.5) — so an expanded name stays an ordinary
/// identifier and a legal git ref and path segment once [`crate::name_segment`] folds
/// it. Going from 1 to 2 renames the service (`base` becomes `base.0`), which reconcile
/// treats as a drop and an add. Each copy carries two extra `env` bindings baked onto its
/// baseline: `AFKD_INSTANCE = i` (matching the suffix) and `AFKD_INSTANCE_COUNT = N`
/// (decision #5).
///
/// `Auto` pushes **copy 0 alone**, named `base.0` from the start (§12.5: "names are `.N`
/// from the start") — the pool's further copies are minted at run time, through the same
/// [`instance_name`] rule — with `AFKD_INSTANCE = 0` and, deliberately, **no**
/// `AFKD_INSTANCE_COUNT`: the `hash % COUNT == INSTANCE` sharding that var exists for
/// cannot be sound over a pool whose size changes, since a shard assigned to a copy that
/// is not alive would never be worked. It is the one expansion that stamps
/// [`Service::pool`], the single thing runtime learns about `instances`.
///
/// Every other field — `line`, `root`, `trigger`, `autostart`, `persist_runs`,
/// `stop_on_error`, `sandbox`, `init`, `on_trigger`, `cleanup`, `group` — is cloned
/// verbatim; the shared authored `line` keeps all copies going stale/reload together
/// under reconcile (`[[effectivedef-includes-source-line]]`). Sizings come from
/// `instances` (keyed by the authored name), defaulting to `Fixed(1)` for any service
/// not present.
fn expand_instances(
    services: Vec<Located<Service>>,
    instances: &HashMap<String, RawInstances>,
) -> Vec<Service> {
    let mut out = Vec::with_capacity(services.len());
    for located in services {
        let svc = located.item;
        let sizing = instances
            .get(&svc.name)
            .copied()
            .unwrap_or(RawInstances::Fixed(1));
        // The instance var every copy carries, copy 0 included; `AFKD_INSTANCE_COUNT` is
        // fixed-only, so it is pushed per branch rather than here.
        let instance_var = |index: usize| EnvBinding {
            name: ENV_INSTANCE.to_string(),
            value: index.to_string(),
            line: svc.line,
        };
        match sizing {
            // `instances 1` / absent ⇒ byte-for-byte today's service (decision #3):
            // no suffix, no injected vars.
            RawInstances::Fixed(count) if count <= 1 => out.push(svc),
            RawInstances::Fixed(count) => {
                for i in 0..count {
                    let mut copy = svc.clone();
                    copy.name = instance_name(&svc.name, i);
                    copy.env.push(instance_var(i));
                    copy.env.push(EnvBinding {
                        name: ENV_INSTANCE_COUNT.to_string(),
                        value: count.to_string(),
                        line: svc.line,
                    });
                    out.push(copy);
                }
            }
            RawInstances::Auto => {
                let mut copy0 = svc.clone();
                copy0.name = instance_name(&svc.name, 0);
                copy0.env.push(instance_var(0));
                copy0.pool = Some(PoolSpec::Auto);
                out.push(copy0);
            }
        }
    }
    out
}

/// An installed companion's or provider's config file, its settings kept typed: they go
/// to the plugin as JSON, not through a v1 settings tree.
fn lower_plugin_config(config: &ir::PluginConfig) -> PluginConfig {
    PluginConfig {
        install: config.install.clone(),
        settings: config
            .settings
            .entries
            .iter()
            .map(|setting| (setting.key.clone(), setting.value.clone()))
            .collect(),
    }
}

/// What [`lower_top`] refused: a value the model cannot hold, or a `keys` binding the
/// keymap refuses (an unknown scope, action or chord, a collision), in the keymap's own
/// words.
#[derive(Debug, Default)]
// `lower_top` and its faults are the loader's alone, and the wasm build has no loader.
#[cfg_attr(target_family = "wasm", expect(dead_code))]
pub(crate) struct TopFaults {
    pub(crate) lower: Vec<LowerError>,
    pub(crate) keys: Vec<Finding>,
}

/// Lowers `top.afkd`'s settings (§17.2), read from `file`, onto the client's model:
/// `endpoint`, `password` and `color` as the client [`TopSetting`] (`None` when none is
/// written), and `keys` merged onto the default [`Keymap`] by the one keymap lowering.
// Called by the loader alone, which the wasm build compiles out.
#[cfg_attr(target_family = "wasm", expect(dead_code))]
pub(crate) fn lower_top(
    settings: &ir::Settings,
    file: &Path,
) -> Result<(Option<TopSetting>, Keymap), TopFaults> {
    let mut lowering = Lowering::default();
    let verbatim = |word: &str| word.to_string();
    let (keys, client): (Vec<_>, Vec<_>) = settings
        .entries
        .iter()
        .cloned()
        .partition(|setting| setting.key == "keys");
    let top = client.first().map(|first| TopSetting {
        line: first.line,
        settings: lowering.tree(
            file,
            &ir::Settings {
                entries: client.clone(),
            },
            &verbatim,
            &verbatim,
        ),
    });
    let blocks: Vec<Located<KeysSetting>> = keys
        .iter()
        .filter_map(|setting| match &setting.value {
            ir::SettingValue::Tree(tree) => Some(Located {
                file: file.to_path_buf(),
                item: KeysSetting {
                    settings: lowering.tree(file, tree, &verbatim, &verbatim),
                    line: setting.line,
                },
            }),
            _ => None,
        })
        .collect();
    let mut faults = TopFaults {
        lower: lowering.errors,
        keys: Vec::new(),
    };
    // A steal across blocks is a warning the keymap lowering raises between two `keys`
    // blocks; `top.afkd` has one, so there is nothing to carry.
    let keymap = lower_keymap(&blocks, &mut faults.keys, &mut Vec::new());
    if faults.lower.is_empty() && faults.keys.is_empty() {
        Ok((top, keymap))
    } else {
        Err(faults)
    }
}

/// A definition's namespace: its package, or none for `main` (§3.6, §20.3).
fn namespace(origin: &ir::Origin) -> String {
    if origin.package == "main" {
        String::new()
    } else {
        origin.package.clone()
    }
}

/// A slot's code: none for a slot with no statements, so nothing downstream mints or
/// wraps a run for it.
fn slot_code(code: &ir::Code) -> Option<Arc<ir::Code>> {
    (!code.body.stmts.is_empty()).then(|| Arc::new(code.clone()))
}

fn lower_proc(proc: &ir::Proc) -> Workflow {
    Workflow {
        name: proc.origin.identity.clone(),
        namespace: namespace(&proc.origin),
        line: proc.origin.line,
        code: Arc::new(proc.code.clone()),
    }
}

/// v1's shape for a value of `atoms`: one is a scalar, any other number a list.
fn atoms_value(mut atoms: Vec<String>) -> SettingsValue {
    if atoms.len() == 1 {
        SettingsValue::Scalar(atoms.remove(0))
    } else {
        SettingsValue::List(atoms)
    }
}

/// Where a construct being lowered is written, for its errors.
#[derive(Clone, Copy)]
struct At<'a> {
    file: &'a Path,
    line: usize,
}

#[derive(Default)]
struct Lowering {
    errors: Vec<LowerError>,
}

impl Lowering {
    fn error(&mut self, at: At<'_>, message: impl Into<String>) {
        self.errors.push(LowerError {
            file: at.file.to_path_buf(),
            line: at.line,
            message: message.into(),
        });
    }

    // --- Values -------------------------------------------------------------------------

    /// `value` as one v1 atom: text as it is, an int in decimal, a float as its `#{…}`
    /// text, a bool as `true`/`false`, a duration in its largest whole unit.
    fn atom(&mut self, at: At<'_>, key: &str, value: &Value) -> Option<String> {
        let text = match value {
            Value::Str(text) => text.clone(),
            Value::Int(_) | Value::Float(_) | Value::Bool(_) => value.interp_text()?,
            Value::Duration(_) => value.to_string(),
            // No schema type admits a struct, an instance or a proc, so none reaches a
            // setting.
            Value::List(_)
            | Value::Map(_)
            | Value::Struct { .. }
            | Value::Instance(_)
            | Value::Proc(_) => {
                self.error(
                    at,
                    format!("{key}: a nested list or map has no v1 spelling"),
                );
                return None;
            }
            // The checker refuses `nil` for every setting but the daemon's `password`, which
            // `daemon` lowers itself.
            Value::Nil => {
                self.error(at, format!("{key}: nil is not a setting value"));
                return None;
            }
        };
        self.literal(at, key, text)
    }

    /// Literal `text`, which must not read as a run reference once lowered.
    fn literal(&mut self, at: At<'_>, key: &str, text: String) -> Option<String> {
        if text.contains(RUN_REF) {
            self.error(
                at,
                format!(
                    "{key}: the text \"{text}\" holds {RUN_REF}, which the runtime would read as a run reference"
                ),
            );
            return None;
        }
        Some(text)
    }

    /// `value`'s atoms: a list's items, or the value alone.
    fn atoms(&mut self, at: At<'_>, key: &str, value: &Value) -> Option<Vec<String>> {
        match value {
            Value::List(items) => items.iter().map(|item| self.atom(at, key, item)).collect(),
            value => Some(vec![self.atom(at, key, value)?]),
        }
    }

    /// Setting `key` = `value` as a v1 settings entry: its inline value, or its nested
    /// block. `word` spells an enum word.
    fn entry(
        &mut self,
        at: At<'_>,
        key: &str,
        value: &ir::SettingValue,
        word: &dyn Fn(&str) -> String,
    ) -> Option<SettingsEntry> {
        let (value, block) = match value {
            ir::SettingValue::Value(Value::Map(entries)) => {
                let entries = entries
                    .iter()
                    .map(|(key, value)| {
                        let value = ir::SettingValue::Value(value.clone());
                        self.entry(at, key, &value, word)
                    })
                    .collect::<Option<Vec<_>>>()?;
                (None, Some(SettingsTree::from_entries(entries)))
            }
            ir::SettingValue::Value(value) => {
                (Some(atoms_value(self.atoms(at, key, value)?)), None)
            }
            ir::SettingValue::Word(w) => (Some(SettingsValue::Scalar(word(w))), None),
            ir::SettingValue::List(items) => {
                let atoms = items
                    .iter()
                    .map(|item| match item {
                        ir::SettingValue::Word(w) => Some(word(w)),
                        ir::SettingValue::Value(value) => self.atom(at, key, value),
                        _ => {
                            self.error(at, format!("{key}: a nested list has no v1 spelling"));
                            None
                        }
                    })
                    .collect::<Option<Vec<_>>>()?;
                (Some(atoms_value(atoms)), None)
            }
            ir::SettingValue::Jitter(lo, hi) => {
                let (lo, hi) = (self.atom(at, key, lo)?, self.atom(at, key, hi)?);
                (Some(SettingsValue::Scalar(format!("{lo}..{hi}"))), None)
            }
            ir::SettingValue::Ref(def) => (Some(SettingsValue::Scalar(def.identity.clone())), None),
            ir::SettingValue::Tree(settings) => (
                None,
                Some(self.tree(at.file, settings, &|k| k.to_string(), word)),
            ),
            // `service` takes every code slot off the tree before it gets here.
            ir::SettingValue::Code(_) => {
                self.error(at, format!("{key} is a code slot"));
                return None;
            }
        };
        Some(SettingsEntry {
            key: key.to_string(),
            line: at.line,
            value,
            block,
        })
    }

    /// `settings` as a v1 settings tree, each key spelled by `rename` and each enum word
    /// by `word`.
    fn tree(
        &mut self,
        file: &Path,
        settings: &ir::Settings,
        rename: &dyn Fn(&str) -> String,
        word: &dyn Fn(&str) -> String,
    ) -> SettingsTree {
        let entries = settings
            .entries
            .iter()
            .filter_map(|setting| {
                let at = At {
                    file,
                    line: setting.line,
                };
                self.entry(at, &rename(&setting.key), &setting.value, word)
            })
            .collect();
        SettingsTree::from_entries(entries)
    }

    /// A setting that must be text: a path, an icon, a lane.
    fn text(&mut self, at: At<'_>, key: &str, value: &ir::SettingValue) -> Option<String> {
        match value {
            ir::SettingValue::Value(value @ Value::Str(_)) => self.atom(at, key, value),
            _ => {
                self.error(at, format!("{key}: expected text"));
                None
            }
        }
    }

    fn bool(&mut self, at: At<'_>, key: &str, value: &ir::SettingValue) -> Option<bool> {
        match value {
            ir::SettingValue::Value(Value::Bool(value)) => Some(*value),
            _ => {
                self.error(at, format!("{key}: expected true or false"));
                None
            }
        }
    }

    fn word<'v>(&mut self, at: At<'_>, key: &str, value: &'v ir::SettingValue) -> Option<&'v str> {
        match value {
            ir::SettingValue::Word(word) => Some(word),
            _ => {
                self.error(at, format!("{key}: expected a bare word"));
                None
            }
        }
    }

    fn reference(&mut self, at: At<'_>, key: &str, value: &ir::SettingValue) -> Option<String> {
        match value {
            ir::SettingValue::Ref(def) => Some(def.identity.clone()),
            _ => {
                self.error(at, format!("{key}: expected a definition"));
                None
            }
        }
    }

    // --- Definitions --------------------------------------------------------------------

    fn queue(&mut self, queue: &ir::Queue, order: usize) -> Queue {
        let origin = &queue.origin;
        let mut parallelism = 1;
        for setting in &queue.settings.entries {
            let at = At {
                file: &origin.file,
                line: setting.line,
            };
            match (&*setting.key, &setting.value) {
                ("capacity", ir::SettingValue::Value(Value::Int(n))) => match usize::try_from(*n) {
                    Ok(n) => parallelism = n,
                    Err(_) => self.error(at, format!("capacity: {n} is not a lane capacity")),
                },
                (key, _) => self.error(at, format!("queue setting `{key}` is not lowered")),
            }
        }
        Queue {
            name: origin.identity.clone(),
            namespace: namespace(origin),
            parallelism,
            line: origin.line,
            file: origin.file.clone(),
            order,
        }
    }

    fn sandbox(&mut self, sandbox: &ir::Sandbox, order: usize) -> Sandbox {
        let origin = &sandbox.origin;
        let policy = self.tree(
            &origin.file,
            &sandbox.settings,
            &|key| key.to_string(),
            &|word| word.to_string(),
        );
        Sandbox {
            name: origin.identity.clone(),
            namespace: namespace(origin),
            line: origin.line,
            file: origin.file.clone(),
            policy: bind_scratch(policy, origin.line),
            order,
        }
    }

    fn agent(&mut self, agent: &ir::Agent) -> Agent {
        let origin = &agent.origin;
        // A plugin kind routes as `<install>.<kind>`, exactly as a service's trigger kind
        // does, so two plugins may share a kind name.
        let (worker_kind, claude, plugin) = match &agent.kind {
            Kind::Builtin(kind) => (kind.clone(), kind == "claude", false),
            Kind::Plugin { install, kind } => (format!("{install}.{kind}"), false, true),
        };
        let mut timeout = DEFAULT_TIMEOUT;
        let mut skills = Vec::new();
        for setting in &agent.settings.entries {
            let at = At {
                file: &origin.file,
                line: setting.line,
            };
            match (&*setting.key, &setting.value) {
                ("timeout", ir::SettingValue::Value(Value::Duration(ms))) => {
                    match u64::try_from(*ms) {
                        Ok(ms) => timeout = Duration::from_millis(ms),
                        Err(_) => self.error(at, "timeout: a deadline cannot be negative"),
                    }
                }
                ("skills", ir::SettingValue::Value(value)) => {
                    skills = self.atoms(at, "skills", value).unwrap_or_default();
                }
                (key @ ("timeout" | "skills"), _) => {
                    self.error(
                        at,
                        format!("{key}: expected a duration or a list of strings"),
                    );
                }
                _ => {}
            }
        }
        let others = ir::Settings {
            entries: agent
                .settings
                .entries
                .iter()
                .filter(|setting| !AGENT_TYPED.contains(&setting.key.as_str()))
                .cloned()
                .collect(),
        };
        let settings = if claude {
            self.tree(&origin.file, &others, &claude_key, &claude_word)
        } else {
            self.tree(&origin.file, &others, &|key| key.to_string(), &|word| {
                word.to_string()
            })
        };
        let settings = session_key(settings);
        let plugin_settings = match plugin {
            true => others
                .entries
                .iter()
                .map(|setting| (setting.key.clone(), setting.value.clone()))
                .collect(),
            false => Vec::new(),
        };
        Agent {
            name: origin.identity.clone(),
            namespace: namespace(origin),
            line: origin.line,
            worker_kind,
            timeout,
            skills,
            settings,
            plugin_settings,
        }
    }

    /// A service, and how many copies of it `instances` asks for.
    fn service(
        &mut self,
        service: &ir::Service,
        reserved: &[String],
    ) -> Option<(Located<Service>, RawInstances)> {
        let origin = &service.origin;
        let errors = self.errors.len();
        let kind = match &service.kind {
            Kind::Builtin(kind) => kind.clone(),
            Kind::Plugin { install, kind } => format!("{install}.{kind}"),
        };
        let mut lowered = Service {
            name: origin.identity.clone(),
            line: origin.line,
            root: PathBuf::from("."),
            trigger: Trigger {
                kind: kind.clone(),
                line: origin.line,
                settings: SettingsTree::default(),
            },
            autostart: true,
            persist_runs: true,
            stop_on_error: false,
            env: Vec::new(),
            sandbox: None,
            queue: None,
            init: None,
            on_trigger: None,
            cleanup: None,
            hooks: Vec::new(),
            group: namespace(origin),
            icon: DEFAULT_ICON.to_string(),
            description: String::new(),
            pool: None,
        };
        let mut sizing = RawInstances::Fixed(1);
        let mut priority = QueuePriority::default();
        let mut trigger = Vec::new();
        for setting in &service.settings.entries {
            let at = At {
                file: &origin.file,
                line: setting.line,
            };
            let (key, value) = (setting.key.as_str(), &setting.value);
            if !reserved.iter().any(|r| r == key) {
                match value {
                    ir::SettingValue::Code(code) if HOOK_SLOTS.contains(&key) => {
                        lowered.hooks.push(TriggerHook {
                            name: key.to_string(),
                            body: slot_code(code),
                        });
                    }
                    ir::SettingValue::Code(_) => self.error(
                        at,
                        format!(
                            "trigger hook `{key}` has no moment afkd runs; afkd runs {} (lang-v2 §13.8)",
                            hook_list()
                        ),
                    ),
                    // A trigger's own key.
                    _ => trigger.push(setting.clone()),
                }
                continue;
            }
            match key {
                "on_start" | "on_run" | "on_stop" => {
                    let ir::SettingValue::Code(code) = value else {
                        self.error(at, format!("{key} is a code slot"));
                        continue;
                    };
                    let body = match key {
                        "on_start" => &mut lowered.init,
                        "on_run" => &mut lowered.on_trigger,
                        _ => &mut lowered.cleanup,
                    };
                    *body = slot_code(code);
                }
                "work_dir" => {
                    if let Some(dir) = self.text(at, key, value) {
                        lowered.root = PathBuf::from(dir);
                    }
                }
                "sandbox" => lowered.sandbox = self.reference(at, key, value),
                "queue" => {
                    if let Some(name) = self.reference(at, key, value) {
                        lowered.queue = Some(QueueRef {
                            name,
                            priority: QueuePriority::Normal,
                        });
                    }
                }
                "priority" => {
                    let word = self.word(at, key, value);
                    match word.and_then(QueuePriority::from_word) {
                        Some(level) => priority = level,
                        None => self.error(at, "priority: expected low, normal or high"),
                    }
                }
                "env" => lowered.env = self.env(at, value),
                "autostart" => lowered.autostart = self.bool(at, key, value).unwrap_or(true),
                "stop_on_fail" => {
                    lowered.stop_on_error = self.bool(at, key, value).unwrap_or(false);
                }
                "keep_runs" => {
                    lowered.persist_runs = self.word(at, key, value) != Some("on_fail");
                }
                "instances" => match value {
                    ir::SettingValue::Value(Value::Int(n)) => match usize::try_from(*n) {
                        Ok(n) => sizing = RawInstances::Fixed(n),
                        Err(_) => self.error(at, format!("instances: {n} is not a count")),
                    },
                    ir::SettingValue::Word(word) if word == "auto" => sizing = RawInstances::Auto,
                    _ => self.error(at, "instances: expected a count or auto"),
                },
                "icon" => {
                    if let Some(icon) = self.text(at, key, value) {
                        lowered.icon = icon;
                    }
                }
                "description" => {
                    if let Some(text) = self.text(at, key, value) {
                        lowered.description = text;
                    }
                }
                _ => self.error(at, format!("service setting `{key}` is not lowered")),
            }
        }
        if let Some(queue) = &mut lowered.queue {
            queue.priority = priority;
        }
        let trigger = ir::Settings { entries: trigger };
        let rename = |key: &str| v1_trigger_key(&kind, key).to_string();
        // v1's monthly day tokens are hyphenated: `first-mon`, `last-weekday` (§13.4).
        let word = |word: &str| {
            if kind == "monthly" {
                word.replace('_', "-")
            } else {
                word.to_string()
            }
        };
        lowered.trigger.settings = self.tree(&origin.file, &trigger, &rename, &word);
        (self.errors.len() == errors).then(|| {
            let located = Located {
                file: origin.file.clone(),
                item: lowered,
            };
            (located, sizing)
        })
    }

    /// A service's `env` map as its bindings. The map is keyed in byte order, not source
    /// order, and nothing depends on it: each binding is its own variable, a key is
    /// written once, and `StripSpans` sorts the bindings anyway.
    fn env(&mut self, at: At<'_>, value: &ir::SettingValue) -> Vec<EnvBinding> {
        let ir::SettingValue::Value(Value::Map(entries)) = value else {
            self.error(at, "env: expected a map");
            return Vec::new();
        };
        entries
            .iter()
            .filter_map(|(name, value)| {
                let value = self.atom(at, name, value)?;
                Some(EnvBinding {
                    name: name.clone(),
                    value,
                    line: at.line,
                })
            })
            .collect()
    }

    /// The `daemon` block (§17.1) as v1's `runs_dir` and `bind { listen; password }`.
    fn daemon(&mut self, daemon: &ir::Daemon) -> (Option<RunsDirSetting>, Option<BindSetting>) {
        let mut runs_dir = None;
        let mut bind = Vec::new();
        let mut password_none = false;
        for setting in &daemon.settings.entries {
            let at = At {
                file: &daemon.file,
                line: setting.line,
            };
            match (setting.key.as_str(), &setting.value) {
                ("runs_dir", value) => {
                    runs_dir = self
                        .text(at, "runs_dir", value)
                        .map(|value| RunsDirSetting {
                            value,
                            line: setting.line,
                        });
                }
                // The checker lets a `nil` password through only when it is written as the
                // value, so this is `password nil`: the endpoint is open (§17.1). v1 then
                // keeps no `password` entry, so nothing downstream can mistake the sentinel.
                ("password", ir::SettingValue::Value(Value::Nil)) => {
                    password_none = true;
                }
                _ => bind.push(setting.clone()),
            }
        }
        let bind = (password_none || !bind.is_empty()).then(|| BindSetting {
            settings: self.tree(
                &daemon.file,
                &ir::Settings { entries: bind },
                &|key| key.to_string(),
                &|word| word.to_string(),
            ),
            password_none,
            line: daemon.line,
        });
        (runs_dir, bind)
    }
}

/// `policy` with the run's scratch dir bound read-write (§10.1): appended to the one
/// `read_write` entry, or as its own entry at `line` when none is written. A policy
/// that lists it already is left as it is.
fn bind_scratch(policy: SettingsTree, line: usize) -> SettingsTree {
    let mut entries = policy.entries().to_vec();
    match entries.iter_mut().find(|entry| entry.key == "read_write") {
        Some(entry) => {
            let mut paths = match entry.value.take() {
                Some(SettingsValue::Scalar(path)) => vec![path],
                Some(SettingsValue::List(paths)) => paths,
                None => Vec::new(),
            };
            if !paths.iter().any(|path| path == SCRATCH_BIND) {
                paths.push(SCRATCH_BIND.to_string());
            }
            entry.value = Some(atoms_value(paths));
        }
        None => entries.push(SettingsEntry {
            key: "read_write".to_string(),
            line,
            value: Some(SettingsValue::Scalar(SCRATCH_BIND.to_string())),
            block: None,
        }),
    }
    SettingsTree::from_entries(entries)
}

/// An agent's settings with `session`'s word as the key the worker keeps its
/// conversation under (§9.4): no key for `none`, the claim's thread for `per_claim`,
/// and `shared` as it is.
fn session_key(settings: SettingsTree) -> SettingsTree {
    let entries = settings
        .entries()
        .iter()
        .filter_map(|entry| {
            let word = match (entry.key.as_str(), &entry.value) {
                ("session", Some(SettingsValue::Scalar(word))) => word.as_str(),
                _ => return Some(entry.clone()),
            };
            let key = match word {
                "none" => return None,
                "per_claim" => CLAIM_SESSION,
                other => other,
            };
            Some(SettingsEntry {
                value: Some(SettingsValue::Scalar(key.to_string())),
                ..entry.clone()
            })
        })
        .collect();
    SettingsTree::from_entries(entries)
}

/// [`HOOK_SLOTS`] as prose: `on_claim, on_done, on_park and on_fail`.
fn hook_list() -> String {
    let [rest @ .., last] = HOOK_SLOTS;
    format!("{} and {last}", rest.join(", "))
}

fn claude_key(key: &str) -> String {
    CLAUDE_KEYS
        .iter()
        .find(|(v2, _)| *v2 == key)
        .map_or(key, |(_, v1)| v1)
        .to_string()
}

fn claude_word(word: &str) -> String {
    CLAUDE_PERMISSION_MODES
        .iter()
        .find(|(v2, _)| *v2 == word)
        .map_or(word, |(_, v1)| v1)
        .to_string()
}

#[cfg(test)]
mod tests {
    //! The value spellings, over hand-built IR; the whole programs are
    //! `tests/lower_v2.rs`'s.

    use super::*;

    fn at() -> At<'static> {
        At {
            file: Path::new("daemon.afkd"),
            line: 7,
        }
    }

    fn entry(value: ir::SettingValue) -> (Option<SettingsEntry>, Vec<LowerError>) {
        let mut lowering = Lowering::default();
        let entry = lowering.entry(at(), "key", &value, &|w| w.to_string());
        (entry, lowering.errors)
    }

    fn scalar(value: ir::SettingValue) -> Option<SettingsValue> {
        let (entry, errors) = entry(value);
        assert!(errors.is_empty(), "{errors:?}");
        entry.and_then(|e| e.value)
    }

    #[test]
    fn v2_trigger_key_inverts_the_lowering_rename() {
        assert_eq!(v2_trigger_key("fswatch", "glob"), "match");
        assert_eq!(v2_trigger_key("webhook", "id"), "secret");
        // A key both languages spell alike, and a renamed key on a kind that keeps it.
        assert_eq!(v2_trigger_key("fswatch", "paths"), "paths");
        assert_eq!(v2_trigger_key("interval", "glob"), "glob");
        // Every rename round-trips, so the two directions cannot drift apart.
        for (kind, v2, v1) in TRIGGER_KEYS {
            assert_eq!(v1_trigger_key(kind, v2), v1, "{kind} {v2}");
            assert_eq!(
                v2_trigger_key(kind, v1_trigger_key(kind, v2)),
                v2,
                "{kind} {v2}"
            );
        }
    }

    #[test]
    fn values_take_v1s_atom_shapes() {
        let list = |items: Vec<Value>| ir::SettingValue::Value(Value::List(items));
        let text = |t: &str| Value::Str(t.into());
        assert_eq!(
            scalar(ir::SettingValue::Value(Value::Duration(90 * 60_000))),
            Some(SettingsValue::Scalar("90m".into()))
        );
        assert_eq!(
            scalar(list(vec![text("日本語 ツール")])),
            Some(SettingsValue::Scalar("日本語 ツール".into()))
        );
        assert_eq!(
            scalar(list(vec![text("Edit"), text("Bash(git push *)")])),
            Some(SettingsValue::List(vec![
                "Edit".into(),
                "Bash(git push *)".into()
            ]))
        );
        assert_eq!(
            scalar(list(Vec::new())),
            Some(SettingsValue::List(Vec::new()))
        );
        assert_eq!(
            scalar(ir::SettingValue::Jitter(
                Value::Duration(120_000),
                Value::Duration(180_000)
            )),
            Some(SettingsValue::Scalar("2m..3m".into()))
        );
        assert_eq!(
            scalar(ir::SettingValue::Value(Value::Bool(false))),
            Some(SettingsValue::Scalar("false".into()))
        );
    }

    /// A tree of `entries`, each a key and its atoms.
    fn tree_of(entries: &[(&str, &[&str])]) -> SettingsTree {
        SettingsTree::from_entries(
            entries
                .iter()
                .map(|(key, atoms)| SettingsEntry {
                    key: key.to_string(),
                    line: 3,
                    value: Some(atoms_value(atoms.iter().map(|a| a.to_string()).collect())),
                    block: None,
                })
                .collect(),
        )
    }

    #[test]
    fn every_sandbox_binds_the_scratch_dir_once() {
        // Appended to what was written, one path or several…
        let one = bind_scratch(
            tree_of(&[("network", &["none"]), ("read_write", &["/srv/リポ"])]),
            9,
        );
        assert_eq!(
            one,
            tree_of(&[
                ("network", &["none"]),
                ("read_write", &["/srv/リポ", SCRATCH_BIND]),
            ])
        );
        let many = bind_scratch(tree_of(&[("read_write", &["/a", "/b c"])]), 9);
        assert_eq!(many.list("read_write"), ["/a", "/b c", SCRATCH_BIND]);
        // …its own entry when none is written, and never twice.
        let none = bind_scratch(tree_of(&[("read_only", &["/usr/"])]), 9);
        assert_eq!(none.opt_scalar("read_write"), Some(SCRATCH_BIND));
        assert_eq!(none.line_of("read_write"), 9);
        assert_eq!(bind_scratch(none.clone(), 9), none);
    }

    #[test]
    fn session_words_become_the_key_a_worker_keeps() {
        let session = |word: &str| {
            session_key(tree_of(&[("model", &["opus"]), ("session", &[word])]))
                .opt_scalar("session")
                .map(str::to_string)
        };
        assert_eq!(session("none"), None);
        assert_eq!(session("per_claim").as_deref(), Some(CLAIM_SESSION));
        assert_eq!(session("shared").as_deref(), Some("shared"));
        let kept = session_key(tree_of(&[("model", &["opus"]), ("session", &["none"])]));
        assert_eq!(kept, tree_of(&[("model", &["opus"])]));
    }

    #[test]
    fn what_the_late_binder_would_misread_is_an_error() {
        let literal = ir::SettingValue::Value(Value::Str("keep @{run:name} literal".into()));
        let (entry_of, errors) = entry(literal);
        assert_eq!(entry_of, None);
        assert_eq!(
            errors[0].to_string(),
            "daemon.afkd:7: key: the text \"keep @{run:name} literal\" holds @{run:, which the runtime would read as a run reference"
        );
    }

    #[test]
    fn claudes_spellings_are_one_table() {
        assert_eq!(claude_key("allow"), "allowed_tools");
        assert_eq!(claude_key("deny"), "disallowed_tools");
        assert_eq!(claude_key("tools"), "tools");
        assert_eq!(claude_word("bypass_permissions"), "bypassPermissions");
        assert_eq!(claude_word("accept_edits"), "acceptEdits");
        assert_eq!(claude_word("dont_ask"), "dontAsk");
        assert_eq!(claude_word("manual"), "manual");
        assert_eq!(claude_word("high"), "high");
    }
}
