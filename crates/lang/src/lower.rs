//! Lowering a checked program onto the runtime model: [`lower`] turns
//! the [`ir::Program`] a clean [`build`](crate::build()) returns into the [`Config`] the
//! engine runs. Declarative settings map onto the providers' settings trees key for key, in
//! the model's spelling, so a provider reads a lowered tree as it reads a parsed one; code is
//! carried whole as [`ir::Code`]. Only what was written goes into a settings tree; its
//! provider owns the defaults.

use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::agent::AgentDecl;
use crate::ast::KindForm;
use crate::env::SCRATCH_BIND;
use crate::ir::{self, Kind};
use crate::model::{
    each_copies, instance_name, Agent, BindSetting, Config, Copies, EnvBinding, Instances,
    PluginConfig, PoolSpec, Queue, QueuePriority, QueueRef, RunsDirSetting, Sandbox, Service,
    Trigger, TriggerHook, Workflow, ENV_INSTANCE, HOOK_SLOTS, MAX_QUEUE_WEIGHT,
};
use crate::resolve::is_main_identity;
use crate::schema;
use crate::settings::{SettingsEntry, SettingsTree, SettingsValue};
use crate::Value;

/// A checked program that the model cannot hold, and where.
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

/// The opening of a run reference, which lowered text must not hold literally.
const RUN_REF: &str = "@{run:";

/// The key a `Per_Item` session is kept under: the claimed item's thread (§9.4).
const ITEM_SESSION: &str = "@{run:thread}";

/// Trigger keys the model spells differently from the config, by kind, as `(kind, written,
/// model)` (§20.2).
const TRIGGER_KEYS: [(&str, &str, &str); 2] =
    [("fswatch", "match", "glob"), ("webhook", "secret", "id")];

/// The model's spelling the lowering gives `key`, a setting of a `kind` trigger as the config
/// writes it (§20.2).
fn model_trigger_key<'a>(kind: &str, key: &'a str) -> &'a str {
    TRIGGER_KEYS
        .iter()
        .find(|(k, written, _)| *k == kind && *written == key)
        .map_or(key, |(_, _, model)| model)
}

/// The spelling the config writes for `key`, a lowered setting of a `kind` trigger: the
/// inverse of [`model_trigger_key`], the lowering's rename (§20.2), so a surface showing a
/// lowered trigger spells its keys the way the config wrote them (`glob` reads `match`). A key
/// both spell alike is `key`.
#[must_use]
pub fn written_trigger_key<'a>(kind: &str, key: &'a str) -> &'a str {
    TRIGGER_KEYS
        .iter()
        .find(|(k, _, model)| *k == kind && *model == key)
        .map_or(key, |(_, written, _)| written)
}

/// The worker settings afkd types on [`Agent`] rather than leaving to the provider.
const AGENT_TYPED: [&str; 2] = ["timeout", "skills"];

/// An agent's deadline when it names none (§9.1).
const DEFAULT_TIMEOUT: Duration = Duration::from_hours(1);

/// Lowers `program`, which `crate::build` built, onto the runtime model.
///
/// # Errors
///
/// `Err` holds every construct the model cannot hold, not only the first.
pub fn lower(program: &ir::Program) -> Result<Config, Vec<LowerError>> {
    let mut lowering = Lowering::default();
    let reserved: Vec<String> = schema::service_reserved()
        .names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let mut services = Vec::new();
    let mut instances = HashMap::new();
    for service in &program.services {
        if let Some((service, sizing)) = lowering.service(service, &reserved) {
            instances.insert(service.name.clone(), sizing);
            services.push(service);
        }
    }
    let (runs_dir, bind) = match &program.daemon {
        Some(daemon) => lowering.daemon(daemon),
        None => (None, None),
    };
    let config = Config {
        workflows: program.procs.iter().map(lower_proc).collect(),
        main: program
            .procs
            .iter()
            .find(|proc| program.script && is_main_identity(&proc.origin.identity))
            .map(lower_main),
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
        // The loader fills it from the imports its files write.
        plugin_imports: Vec::new(),
        runs_dir,
        bind,
        secrets: program.secrets.clone(),
    };
    if lowering.errors.is_empty() {
        Ok(config)
    } else {
        Err(lowering.errors)
    }
}

/// Lowers `agent`, one a local's call made when its code ran (§9.1), onto the runtime
/// model, as [`lower`] lowers a declared one.
///
/// # Errors
///
/// `Err` is the first thing in it the model cannot hold, in words.
pub fn lower_agent(agent: &ir::Agent) -> Result<Agent, String> {
    let mut lowering = Lowering::default();
    let lowered = lowering.agent(agent);
    match lowering.errors.into_iter().next() {
        Some(error) => Err(error.message),
        None => Ok(lowered),
    }
}

/// The agent a call to `agent` runs with when it sets `settings` for itself, their values
/// `values` in order (§9.3): each lowered as the agent's own setting of its key is, in place
/// of it, for that call alone. Its name, and so its conversations, are the agent's.
///
/// # Errors
///
/// `Err` is the first value the model cannot hold, in words.
pub fn agent_for_call(
    agent: &Agent,
    settings: &[ir::MadeArg],
    values: Vec<Value>,
) -> Result<Agent, String> {
    let mut lowering = Lowering::default();
    let mut called = agent.clone();
    let mut others = ir::Settings::default();
    for setting in settings
        .iter()
        .zip(values)
        .map(|(arg, value)| arg.setting(value))
    {
        let at = At {
            file: &agent.file,
            line: setting.line,
        };
        match (&*setting.key, &setting.value) {
            ("timeout", ir::SettingValue::Value(Value::Duration(ms))) => {
                called.timeout = lowering.deadline(at, *ms).unwrap_or(called.timeout);
            }
            ("timeout", _) => lowering.error(at, "timeout: expected a duration"),
            _ => others.entries.push(setting),
        }
    }
    let tree = lowering.tree(&agent.file, &others, &|key| key.to_owned(), &|word| {
        lowered_word(agent.declared, word)
    });
    let set = |key: &str| tree.entries().iter().any(|entry| entry.key == key);
    let entries = (agent.settings.entries().iter())
        .filter(|entry| !set(&entry.key))
        .chain(tree.entries())
        .cloned()
        .collect();
    called.settings = SettingsTree::from_entries(entries);
    // A plugin kind's worker sends its settings as they were typed (§16.3).
    if agent.declared.is_none() {
        let set = |key: &str| others.entries.iter().any(|setting| setting.key == key);
        called.plugin_settings.retain(|(key, _)| !set(key));
        called.plugin_settings.extend(
            others
                .entries
                .into_iter()
                .map(|setting| (setting.key, setting.value)),
        );
    }
    match lowering.errors.into_iter().next() {
        Some(error) => Err(error.message),
        None => Ok(called),
    }
}

/// Materializes each lowered service into its `instances` copies, after all validation ran
/// over the single authored block.
///
/// An `n(N)` count is an elastic pool's ceiling, so a service is its copy 0 alone, the app's
/// pool controller minting the rest. A count of 1, `n(1)` or an `on` whose counts are all 1,
/// keeps the bare name and no pool. Above 1 the service is named by [`instance_name`] with
/// `AFKD_INSTANCE` 0 on its baseline, and carries [`Service::pool`]: `n(N)` as
/// [`PoolSpec::PerConfig`], `on` as [`PoolSpec::PerMachine`] of its largest `n` count, which
/// placement narrows to the count of the pattern the machine's name matches. No count is
/// injected: a `hash % COUNT` shard cannot be sound over a pool whose size changes. The
/// name is fixed here, by the largest entry (an N, or a list's length), rather than by the
/// machine the service lands on. Every copy keeps the authored `line`, so all copies go
/// stale on reload together.
///
/// An `each(LIST)` is one service per string, by [`each_copies`], no pool: a fixed copy
/// each, which a joined machine places as it does a single service. Under `on`, the service
/// stays one recipe, named `.0` above one copy and with `AFKD_INSTANCE` "0" on its baseline
/// whenever it is `.0` or any entry is `each`, and placement expands the entry a machine
/// matches into its copies.
fn expand_instances(
    services: Vec<Service>,
    instances: &HashMap<String, Instances>,
) -> Vec<Service> {
    let mut out = Vec::with_capacity(services.len());
    for mut svc in services {
        let sizing = instances
            .get(&svc.name)
            .cloned()
            .unwrap_or(Instances::Copies(Copies::N(1)));
        // Whether the service is named `.0`, whether it carries `AFKD_INSTANCE`, and its pool.
        let (named, bound, pool) = match sizing {
            Instances::Copies(Copies::Each(strings)) => {
                out.extend(each_copies(&svc, &strings));
                continue;
            }
            Instances::Copies(Copies::N(count)) => (
                count > 1,
                count > 1,
                (count > 1).then_some(PoolSpec::PerConfig(count)),
            ),
            Instances::On(patterns) => {
                let largest = patterns.iter().map(|entry| entry.copies.count()).max();
                let largest_pool = patterns
                    .iter()
                    .filter_map(|entry| match entry.copies {
                        Copies::N(count) if count > 1 => Some(count),
                        _ => None,
                    })
                    .max();
                let any_each = patterns
                    .iter()
                    .any(|entry| matches!(entry.copies, Copies::Each(_)));
                svc.on = patterns;
                let named = largest > Some(1);
                (
                    named,
                    named || any_each,
                    largest_pool.map(PoolSpec::PerMachine),
                )
            }
        };
        // No suffix and no injected var for a single plain copy.
        if bound {
            svc.env.push(EnvBinding {
                name: ENV_INSTANCE.to_owned(),
                value: "0".to_owned(),
                line: svc.line,
            });
        }
        if named {
            svc.name = instance_name(&svc.name, 0);
        }
        svc.pool = pool;
        out.push(svc);
    }
    out
}

/// An installed plugin's config file, its settings kept typed: they go to the plugin as
/// JSON, not through a settings tree.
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

/// The key a worker or trigger `kind` routes by: a compiled-in kind's name, or a plugin
/// kind's `<install>.<kind>`, so two plugins may share a kind name.
fn kind_key(kind: &Kind) -> String {
    match kind {
        Kind::Builtin(kind) => kind.clone(),
        Kind::Agent(decl) => decl.kind.clone(),
        Kind::Plugin { install, kind } => format!("{install}.{kind}"),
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
        tools: proc.tools.clone(),
    }
}

/// A script's `main` as a run slot (§3.7): its parameter, when it declares one, becomes the
/// slot's, so the run passes it the arguments and never the run.
fn lower_main(proc: &ir::Proc) -> Arc<ir::Code> {
    let code = &proc.code;
    Arc::new(ir::Code {
        name: "main".to_owned(),
        slot_params: code
            .params
            .iter()
            .map(|param| Some(param.name.clone()))
            .collect(),
        passed_run: false,
        params: Vec::new(),
        ..code.clone()
    })
}

/// The model's shape for a value of `atoms`: one is a scalar, any other number a list.
pub(crate) fn atoms_value(mut atoms: Vec<String>) -> SettingsValue {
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

    /// `value` as one atom in the model's spelling: text as it is, an int in decimal, a float as
    /// its `#{…}` text, a bool as `true`/`false`, a duration in its largest whole unit.
    fn atom(&mut self, at: At<'_>, key: &str, value: &Value) -> Option<String> {
        let text = match value {
            Value::Str(text) => text.clone(),
            Value::Int(_) | Value::Float(_) | Value::Bool(_) => value.interp_text()?,
            Value::Duration(_) => value.to_string(),
            // No schema type admits an enum's member that carries values, a std error, a
            // time or a proc, bound, composed or plain, so none reaches a setting; a
            // struct is a block of its own and a list of structs one block each.
            Value::Time { .. }
            | Value::List(_)
            | Value::Map(_)
            | Value::Struct { .. }
            | Value::Member { .. }
            | Value::Error(_)
            | Value::Proc(_)
            | Value::Bound(_)
            | Value::Composed(_) => {
                self.error(
                    at,
                    format!("{key}: a nested list or map has no settings-tree form"),
                );
                return None;
            }
            // The checker refuses `nil` for every setting but the daemon's `password`, which
            // `daemon` lowers itself, and a plugin's optional one, which `entry` lowers.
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

    /// Setting `key` = `value` as a settings entry in the model's spelling: its inline value, or
    /// its nested block. `word` spells an enum word.
    fn entry(
        &mut self,
        at: At<'_>,
        key: &str,
        value: &ir::SettingValue,
        word: &dyn Fn(&str) -> String,
    ) -> Option<SettingsEntry> {
        let (value, block) = match value {
            // A plugin's struct is a block of its fields, as a map is (§16.3).
            ir::SettingValue::Value(
                Value::Map(entries)
                | Value::Struct {
                    fields: entries, ..
                },
            ) => {
                let entries = entries
                    .iter()
                    .map(|(key, value)| {
                        let value = ir::SettingValue::Value(value.clone());
                        self.entry(at, key, &value, word)
                    })
                    .collect::<Option<Vec<_>>>()?;
                (None, Some(SettingsTree::from_entries(entries)))
            }
            // A plugin's `T?` setting or struct field written `nil` (§16.3).
            ir::SettingValue::Value(Value::Nil) => (Some(SettingsValue::Nil), None),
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
                            self.error(
                                at,
                                format!("{key}: a nested list has no settings-tree form"),
                            );
                            None
                        }
                    })
                    .collect::<Option<Vec<_>>>()?;
                (Some(atoms_value(atoms)), None)
            }
            ir::SettingValue::Jitter(lo, hi) => {
                let (lo, hi) = (self.atom(at, key, lo)?, self.atom(at, key, hi)?);
                (Some(SettingsValue::Scalar(format!("{lo}~{hi}"))), None)
            }
            ir::SettingValue::Ref(def) => (Some(SettingsValue::Scalar(def.identity.clone())), None),
            ir::SettingValue::Tree(settings) => (
                None,
                Some(self.tree(at.file, settings, &|k| k.to_owned(), word)),
            ),
            // `service` takes every code slot off the tree before it gets here.
            ir::SettingValue::Code(_) => {
                self.error(at, format!("{key} is a code slot"));
                return None;
            }
            // Only a service's `queue` takes a place, and `service` reads it itself.
            ir::SettingValue::Place(..) => {
                self.error(
                    at,
                    format!("{key}: a queue place has no settings-tree form"),
                );
                return None;
            }
            // Only a service's `instances` takes a form, and `service` reads it itself.
            ir::SettingValue::Instances(_) => {
                self.error(
                    at,
                    format!("{key}: an instances value has no settings-tree form"),
                );
                return None;
            }
        };
        Some(SettingsEntry {
            key: key.to_owned(),
            line: at.line,
            value,
            block,
        })
    }

    /// `settings` as a settings tree in the model's spelling, each key spelled by `rename` and
    /// each enum word by `word`. An error names the key as the config wrote it, not as `rename`
    /// spells it.
    fn tree(
        &mut self,
        file: &Path,
        settings: &ir::Settings,
        rename: &dyn Fn(&str) -> String,
        word: &dyn Fn(&str) -> String,
    ) -> SettingsTree {
        let mut entries = Vec::with_capacity(settings.entries.len());
        for setting in &settings.entries {
            let at = At {
                file,
                line: setting.line,
            };
            // A list of a plugin's structs is one block per struct, the key repeated, as a
            // repeatable key's entries are (§16.3).
            let values = match &setting.value {
                ir::SettingValue::Value(Value::List(items))
                    if !items.is_empty()
                        && items
                            .iter()
                            .all(|item| matches!(item, Value::Struct { .. })) =>
                {
                    items
                        .iter()
                        .map(|item| ir::SettingValue::Value(item.clone()))
                        .collect()
                }
                value => vec![value.clone()],
            };
            for value in &values {
                if let Some(entry) = self.entry(at, &setting.key, value, word) {
                    entries.push(SettingsEntry {
                        key: rename(&setting.key),
                        ..entry
                    });
                }
            }
        }
        SettingsTree::from_entries(entries)
    }

    /// A setting that must be text: a path, a lane.
    fn text(&mut self, at: At<'_>, key: &str, value: &ir::SettingValue) -> Option<String> {
        if let ir::SettingValue::Value(value @ Value::Str(_)) = value {
            self.atom(at, key, value)
        } else {
            self.error(at, format!("{key}: expected text"));
            None
        }
    }

    fn bool(&mut self, at: At<'_>, key: &str, value: &ir::SettingValue) -> Option<bool> {
        if let ir::SettingValue::Value(Value::Bool(value)) = value {
            Some(*value)
        } else {
            self.error(at, format!("{key}: expected true or false"));
            None
        }
    }

    fn word<'v>(&mut self, at: At<'_>, key: &str, value: &'v ir::SettingValue) -> Option<&'v str> {
        if let ir::SettingValue::Word(word) = value {
            Some(word)
        } else {
            self.error(at, format!("{key}: expected a bare word"));
            None
        }
    }

    fn reference(&mut self, at: At<'_>, key: &str, value: &ir::SettingValue) -> Option<String> {
        if let ir::SettingValue::Ref(def) = value {
            Some(def.identity.clone())
        } else {
            self.error(at, format!("{key}: expected a definition"));
            None
        }
    }

    /// A service's `queue`: a bare lane, `Normal` at weight 1, or a lane and the place
    /// written on it (§9.2).
    fn queue_ref(&mut self, at: At<'_>, value: &ir::SettingValue) -> Option<QueueRef> {
        let ir::SettingValue::Place(def, args) = value else {
            return self.reference(at, "queue", value).map(|name| QueueRef {
                name,
                priority: QueuePriority::Normal,
                weight: NonZeroU32::MIN,
            });
        };
        let mut place = QueueRef {
            name: def.identity.clone(),
            priority: QueuePriority::Normal,
            weight: NonZeroU32::MIN,
        };
        for (name, arg) in args {
            match (name.as_str(), arg) {
                ("priority", Value::Str(word)) => match QueuePriority::from_word(word) {
                    Some(level) => place.priority = level,
                    None => self.error(at, format!("queue: priority {word} is no level")),
                },
                ("weight", Value::Int(n)) => {
                    match u32::try_from(*n).ok().and_then(NonZeroU32::new) {
                        Some(weight) if weight.get() <= MAX_QUEUE_WEIGHT => place.weight = weight,
                        _ => self.error(
                            at,
                            format!("queue: weight must be 1 to {MAX_QUEUE_WEIGHT}, not {n}"),
                        ),
                    }
                }
                _ => self.error(at, format!("queue: {name} is no argument of a place")),
            }
        }
        Some(place)
    }

    fn queue(&mut self, queue: &ir::Queue, order: usize) -> Queue {
        let origin = &queue.origin;
        let mut capacity = 1;
        for setting in &queue.settings.entries {
            let at = At {
                file: &origin.file,
                line: setting.line,
            };
            match (&*setting.key, &setting.value) {
                ("capacity", ir::SettingValue::Value(Value::Int(n))) => match usize::try_from(*n) {
                    Ok(n) => capacity = n,
                    Err(_) => self.error(at, format!("capacity: {n} is not a lane capacity")),
                },
                (key, _) => self.error(at, format!("queue setting `{key}` is not lowered")),
            }
        }
        Queue {
            name: origin.identity.clone(),
            namespace: namespace(origin),
            capacity,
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
            &|key| key.to_owned(),
            &|word| word.to_owned(),
        );
        Sandbox {
            name: origin.identity.clone(),
            namespace: namespace(origin),
            line: origin.line,
            file: origin.file.clone(),
            policy: bind_scratch(&policy, origin.line),
            order,
        }
    }

    fn agent(&mut self, agent: &ir::Agent) -> Agent {
        let origin = &agent.origin;
        let worker_kind = kind_key(&agent.kind);
        let declared = match &agent.kind {
            Kind::Agent(decl) => Some(*decl),
            Kind::Builtin(_) | Kind::Plugin { .. } => None,
        };
        let plugin = matches!(agent.kind, Kind::Plugin { .. });
        let mut timeout = DEFAULT_TIMEOUT;
        let mut skills = Vec::new();
        for setting in &agent.settings.entries {
            let at = At {
                file: &origin.file,
                line: setting.line,
            };
            match (&*setting.key, &setting.value) {
                ("timeout", ir::SettingValue::Value(Value::Duration(ms))) => {
                    timeout = self.deadline(at, *ms).unwrap_or(timeout);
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
        self.agent_tools(&origin.file, &worker_kind, declared, &agent.settings);
        let others = ir::Settings {
            entries: agent
                .settings
                .entries
                .iter()
                .filter(|setting| !AGENT_TYPED.contains(&setting.key.as_str()))
                .cloned()
                .collect(),
        };
        let settings = self.tree(&origin.file, &others, &|key| key.to_owned(), &|word| {
            lowered_word(declared, word)
        });
        let settings = session_key(&settings);
        let plugin_settings = if plugin {
            others
                .entries
                .iter()
                .map(|setting| (setting.key.clone(), setting.value.clone()))
                .collect()
        } else {
            Vec::new()
        };
        Agent {
            name: origin.identity.clone(),
            configuration: None,
            namespace: namespace(origin),
            line: origin.line,
            file: origin.file.clone(),
            worker_kind,
            timeout,
            skills,
            settings,
            plugin_settings,
            reply: agent.reply.clone(),
            tools: agent.tools.clone(),
            declared,
        }
    }

    /// The refusals of the own tools an agent of kind `kind`, declared as `decl` unless a
    /// plugin's, is given in `allow` and taken in `deny` (§9.1), which the checker reports
    /// where it knows the values: what a local agent is made with at run time fails its run
    /// with the same words.
    fn agent_tools(
        &mut self,
        file: &Path,
        kind: &str,
        decl: Option<&AgentDecl>,
        settings: &ir::Settings,
    ) {
        let setting = |key: &str| settings.entries.iter().find(|setting| setting.key == key);
        let items = |key: &str| -> Vec<(usize, &str)> {
            let Some(setting) = setting(key) else {
                return Vec::new();
            };
            let ir::SettingValue::Value(Value::List(items)) = &setting.value else {
                return Vec::new();
            };
            items
                .iter()
                .filter_map(|item| match item {
                    Value::Str(item) => Some((setting.line, item.as_str())),
                    _ => None,
                })
                .collect()
        };
        let rules = decl.is_some_and(|decl| decl.rules);
        let bypass = decl.and_then(|decl| decl.bypass.as_ref()).filter(|bypass| {
            setting(&bypass.setting).is_some_and(|set| match &set.value {
                ir::SettingValue::Word(word) | ir::SettingValue::Value(Value::Str(word)) => {
                    *word == bypass.word
                }
                _ => false,
            })
        });
        let faults = schema::tool_faults(
            kind,
            rules,
            &items("allow"),
            &items("deny"),
            bypass,
            KindForm::Call,
        );
        for fault in faults {
            self.error(
                At {
                    file,
                    line: fault.at,
                },
                fault.message,
            );
        }
    }

    /// A `timeout` of `ms` milliseconds as an agent's deadline.
    fn deadline(&mut self, at: At<'_>, ms: i64) -> Option<Duration> {
        let deadline = u64::try_from(ms).ok().map(Duration::from_millis);
        if deadline.is_none() {
            self.error(at, "timeout: a deadline cannot be negative");
        }
        deadline
    }

    /// A service, and how many copies of it `instances` asks for.
    fn service(
        &mut self,
        service: &ir::Service,
        reserved: &[String],
    ) -> Option<(Service, Instances)> {
        let origin = &service.origin;
        let errors = self.errors.len();
        let kind = kind_key(&service.kind);
        let mut lowered = Service {
            name: origin.identity.clone(),
            configuration: None,
            line: origin.line,
            file: origin.file.clone(),
            root: PathBuf::from("."),
            trigger: Trigger {
                kind: kind.clone(),
                line: origin.line,
                settings: SettingsTree::default(),
            },
            autostart: true,
            persist_runs: false,
            stop_on_error: false,
            env: Vec::new(),
            sandbox: None,
            queue: None,
            init: None,
            on_trigger: None,
            cleanup: None,
            hooks: Vec::new(),
            group: namespace(origin),
            description: String::new(),
            pool: None,
            on: Vec::new(),
        };
        let mut sizing = Instances::Copies(Copies::N(1));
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
                            name: key.to_owned(),
                            body: slot_code(code),
                        });
                    }
                    ir::SettingValue::Code(_) => self.error(
                        at,
                        format!(
                            "trigger hook `{key}` has no moment the daemon runs; the daemon runs {} (reference §11.9)",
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
                "jail" => lowered.sandbox = self.reference(at, key, value),
                "queue" => lowered.queue = self.queue_ref(at, value),
                "env" => lowered.env = self.env(at, value),
                "autostart" => lowered.autostart = self.bool(at, key, value).unwrap_or(true),
                "stop_on_fail" => {
                    lowered.stop_on_error = self.bool(at, key, value).unwrap_or(false);
                }
                "keep_runs" => {
                    lowered.persist_runs = self.word(at, key, value) == Some("Always");
                }
                "instances" => match value {
                    ir::SettingValue::Instances(form) => sizing = form.clone(),
                    _ => self.error(at, "instances: expected a form"),
                },
                "description" => {
                    if let Some(text) = self.text(at, key, value) {
                        lowered.description = text;
                    }
                }
                _ => self.error(at, format!("service setting `{key}` is not lowered")),
            }
        }
        let trigger = ir::Settings { entries: trigger };
        let rename = |key: &str| model_trigger_key(&kind, key).to_owned();
        lowered.trigger.settings =
            self.tree(&origin.file, &trigger, &rename, &|word| word.to_owned());
        (self.errors.len() == errors).then_some((lowered, sizing))
    }

    /// A service's `env` map as its bindings; its byte order is immaterial, since
    /// `StripSpans` sorts the bindings anyway.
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

    /// The `daemon` block (§17.1) as the model's `runs_dir` and `bind { listen; password }`.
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
                // A `nil` password is `password nil`: the endpoint is open, and no `password`
                // entry is kept, so nothing downstream can mistake the sentinel.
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
                &|key| key.to_owned(),
                &|word| word.to_owned(),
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
fn bind_scratch(policy: &SettingsTree, line: usize) -> SettingsTree {
    let mut entries = policy.entries().to_vec();
    match entries.iter_mut().find(|entry| entry.key == "read_write") {
        Some(entry) => {
            let mut paths = match entry.value.take() {
                Some(SettingsValue::Scalar(path)) => vec![path],
                Some(SettingsValue::List(paths)) => paths,
                // A sandbox's setting is never a plugin's, so never `nil`.
                Some(SettingsValue::Nil) | None => Vec::new(),
            };
            if !paths.iter().any(|path| path == SCRATCH_BIND) {
                paths.push(SCRATCH_BIND.to_owned());
            }
            entry.value = Some(atoms_value(paths));
        }
        None => entries.push(SettingsEntry {
            key: "read_write".to_owned(),
            line,
            value: Some(SettingsValue::Scalar(SCRATCH_BIND.to_owned())),
            block: None,
        }),
    }
    SettingsTree::from_entries(entries)
}

/// An agent's settings with `session`'s word as the key the worker keeps its
/// conversation under (§9.4): no key for `Fresh`, the claim's thread for `Per_Item`,
/// and `Shared` as the key `shared`, so a conversation id is the one it always was.
fn session_key(settings: &SettingsTree) -> SettingsTree {
    let entries = settings
        .entries()
        .iter()
        .filter_map(|entry| {
            let word = match (entry.key.as_str(), &entry.value) {
                ("session", Some(SettingsValue::Scalar(word))) => word.as_str(),
                _ => return Some(entry.clone()),
            };
            let key = match word {
                "Fresh" => return None,
                "Per_Item" => ITEM_SESSION,
                "Shared" => "shared",
                other => other,
            };
            Some(SettingsEntry {
                value: Some(SettingsValue::Scalar(key.to_owned())),
                ..entry.clone()
            })
        })
        .collect();
    SettingsTree::from_entries(entries)
}

/// How the worker of a kind declared as `decl` spells setting word `word`: as itself for a
/// plugin's kind.
fn lowered_word(decl: Option<&AgentDecl>, word: &str) -> String {
    decl.map_or_else(|| word.to_owned(), |decl| decl.lowered_word(word))
}

/// [`HOOK_SLOTS`] as prose: `on_claim, on_done, on_park and on_fail`.
fn hook_list() -> String {
    let [rest @ .., last] = HOOK_SLOTS;
    format!("{} and {last}", rest.join(", "))
}

/// The value spellings, over hand-built IR; the whole programs are
/// `tests/lower_program.rs`'s.
#[cfg(test)]
mod tests {
    use super::*;

    fn at() -> At<'static> {
        At {
            file: Path::new("daemon.afk"),
            line: 7,
        }
    }

    /// The kind of fixture agent kind `kind`.
    fn declared(kind: &str) -> Kind {
        Kind::Agent(crate::agent::find(crate::agent::fixture(), kind).expect("a fixture kind"))
    }

    fn entry(value: &ir::SettingValue) -> (Option<SettingsEntry>, Vec<LowerError>) {
        let mut lowering = Lowering::default();
        let entry = lowering.entry(at(), "key", value, &|w| w.to_owned());
        (entry, lowering.errors)
    }

    fn scalar(value: &ir::SettingValue) -> Option<SettingsValue> {
        let (entry, errors) = entry(value);
        assert!(errors.is_empty(), "{errors:?}");
        entry.and_then(|e| e.value)
    }

    /// Setting `key` to `value`, on line 4.
    fn set(key: &str, value: ir::SettingValue) -> ir::Setting {
        ir::Setting {
            key: key.into(),
            value,
            line: 4,
        }
    }

    /// The argument of a made agent for `key`, read off local `key` when its call runs.
    fn made_arg(key: &str, word: bool) -> ir::MadeArg {
        ir::MadeArg {
            key: key.into(),
            line: 4,
            value: ir::Expr::Local(key.into()),
            word,
        }
    }

    /// An agent `pick::writer` of `kind` with `entries`.
    fn agent_of(kind: &Kind, entries: Vec<ir::Setting>) -> ir::Agent {
        ir::Agent {
            origin: ir::Origin {
                identity: "pick::writer".into(),
                package: "main".into(),
                file: "daemon.afk".into(),
                line: 4,
            },
            kind: kind.clone(),
            settings: ir::Settings { entries },
            reply: None,
            tools: Vec::new(),
        }
    }

    #[test]
    fn an_agent_made_at_run_time_lowers_as_one_written_at_load() {
        // `writer := claude.agent(model=m, effort=e, allow=a, timeout=5m,
        // permission_mode=Dont_Ask)` with `m`, `e` and `a` known when it runs,
        // and a plugin kind's alike: each lowers to the agent written with those values.
        use ir::SettingValue::{Value as Val, Word};
        let text = |t: &str| Value::Str(t.into());
        let claude = declared("claude");
        let known = vec![
            set("timeout", Val(Value::Duration(300_000))),
            set("permission_mode", Word("Dont_Ask".into())),
        ];
        let made = ir::MadeAgent {
            base: agent_of(&claude, known.clone()),
            args: vec![
                made_arg("model", false),
                made_arg("effort", true),
                made_arg("allow", false),
            ],
            tools: None,
        };
        let allowed = Value::List(vec![text("Bash(git status:*)")]);
        let values = vec![
            text("claude-sonnet-5 — 日本 ✓"),
            text("High"),
            allowed.clone(),
        ];
        let lowered = lower_agent(&made.with_values(values)).expect("the made agent lowers");
        let mut written = known;
        written.extend([
            set("model", Val(text("claude-sonnet-5 — 日本 ✓"))),
            set("effort", Word("High".into())),
            set("allow", Val(allowed)),
        ]);
        assert_eq!(
            lowered,
            Lowering::default().agent(&agent_of(&claude, written))
        );
        assert_eq!(lowered.name, "pick::writer");
        assert_eq!(lowered.timeout, Duration::from_secs(300));
        let read = |key: &str| lowered.settings.opt_scalar(key);
        assert_eq!(read("model"), Some("claude-sonnet-5 — 日本 ✓"));
        assert_eq!(read("effort"), Some("high"));
        assert_eq!(read("allow"), Some("Bash(git status:*)"));
        assert_eq!(read("permission_mode"), Some("dontAsk"));

        let scribe = Kind::Plugin {
            install: "@test/scribe".into(),
            kind: "deep".into(),
        };
        let made = ir::MadeAgent {
            base: agent_of(&scribe, vec![set("label", Val(text("ünï")))]),
            args: vec![made_arg("tier", true), made_arg("model", false)],
            tools: None,
        };
        let lowered = lower_agent(&made.with_values(vec![text("Large"), text("scribe-2")]))
            .expect("the made agent lowers");
        let written = vec![
            set("label", Val(text("ünï"))),
            set("tier", Word("Large".into())),
            set("model", Val(text("scribe-2"))),
        ];
        assert_eq!(
            lowered,
            Lowering::default().agent(&agent_of(&scribe, written))
        );
        assert_eq!(
            lowered.plugin_settings,
            [
                ("label".to_owned(), Val(text("ünï"))),
                ("tier".to_owned(), Word("Large".into())),
                ("model".to_owned(), Val(text("scribe-2"))),
            ]
        );
    }

    #[test]
    fn own_tools_a_local_agent_is_made_with_at_run_time_are_judged_as_written() {
        // `writer := claude.agent(allow=a, deny=d, permission_mode=p)` with `a`, `d` and
        // `p` known when it runs: what the checker refuses at load fails the made agent with
        // its words, a plugin kind named by its key.
        use ir::SettingValue::Word;
        let list = |items: &[&str]| {
            Value::List(
                items
                    .iter()
                    .map(|item| Value::Str((*item).into()))
                    .collect(),
            )
        };
        let claude = declared("claude");
        let scribe = Kind::Plugin {
            install: "@test/scribe".into(),
            kind: "deep".into(),
        };
        let made = |kind: &Kind, mode: &str, allow: &[&str], deny: &[&str]| {
            let made = ir::MadeAgent {
                base: agent_of(kind, vec![set("permission_mode", Word(mode.into()))]),
                args: vec![made_arg("allow", false), made_arg("deny", false)],
                tools: None,
            };
            lower_agent(&made.with_values(vec![list(allow), list(deny)]))
        };
        for (kind, mode, allow, deny, refused) in [
            (
                &claude,
                "Bypass_Permissions",
                &["Read", "Bash(make *)"][..],
                &[][..],
                Some("under Bypass_Permissions the rule \"Bash(make *)\" refuses nothing"),
            ),
            (
                &claude,
                "Dont_Ask",
                &["Read", "Bash(make *)", "Bash(git diff *)"],
                &["Bash"],
                Some("deny takes away Bash, which allow gives"),
            ),
            (
                &scribe,
                "Dont_Ask",
                &["Read"],
                &["Bash(rm *)"],
                Some("@test/scribe.deep takes no rules in deny"),
            ),
            (
                &claude,
                "Bypass_Permissions",
                &["Read", "Bash"],
                &["Bash(glab *)", "WebFetch"],
                None,
            ),
            (
                &claude,
                "Dont_Ask",
                &["Bash(make *)"],
                &["Bash(rm *)"],
                None,
            ),
            (
                &claude,
                "Bypass_Permissions",
                &["Read", "mcp__github__create_pull_request"],
                &[],
                Some(
                    "under Bypass_Permissions the MCP tool \"mcp__github__create_pull_request\" \
                     gives every tool of its server",
                ),
            ),
            (
                &claude,
                "Bypass_Permissions",
                &["Read", "mcp__github__*", "mcp__linear"],
                &[],
                None,
            ),
            (
                &claude,
                "Dont_Ask",
                &["Read", "mcp__github__create_pull_request"],
                &[],
                None,
            ),
        ] {
            match (made(kind, mode, allow, deny), refused) {
                (Err(message), Some(refused)) => assert_eq!(message, refused),
                (Ok(_), None) => {}
                (got, want) => panic!("{allow:?} {deny:?} under {mode}: {got:?}, not {want:?}"),
            }
        }
    }

    #[test]
    fn an_empty_allow_is_written_and_an_unset_one_is_not() {
        // `allow=[ ]` gives the agent no tools, where no `~allow` gives it every tool, so
        // the worker reads the two apart.
        let claude = declared("claude");
        let empty = ir::SettingValue::Value(Value::List(Vec::new()));
        let lowered = Lowering::default().agent(&agent_of(&claude, vec![set("allow", empty)]));
        assert!(lowered.settings.has("allow"), "{:?}", lowered.settings);
        assert_eq!(lowered.settings.list("allow"), [] as [String; 0]);
        let unset = Lowering::default().agent(&agent_of(&claude, Vec::new()));
        assert!(!unset.settings.has("allow"), "{:?}", unset.settings);
    }

    #[test]
    fn a_call_sets_its_own_settings_in_place_of_the_agents() {
        // `ask critic("p", model=m, effort=e, timeout=t)` with `m`, `e` and `t` known when it
        // runs: each lowered as the agent's own, in its place, the rest kept as lowered.
        use ir::SettingValue::{Value as Val, Word};
        let text = |t: &str| Value::Str(t.into());
        let written = |kind: &str, effort: &str, mode: Option<&str>| {
            let mut entries = vec![
                set("model", Val(text("sonnet"))),
                set("effort", Word(effort.into())),
                set("timeout", Val(Value::Duration(1_200_000))),
                set("session", Word("Shared".into())),
            ];
            entries.extend(mode.map(|mode| set("permission_mode", Word(mode.into()))));
            let agent = agent_of(&declared(kind), entries);
            Lowering::default().agent(&agent)
        };
        let args = [
            made_arg("model", false),
            made_arg("effort", true),
            made_arg("timeout", false),
        ];
        let values = || {
            vec![
                text("claude-opus-5 — 日本 ✓"),
                text("High"),
                Value::Duration(50),
            ]
        };
        for (kind, mode, spelled) in [
            (
                "claude",
                Some("Bypass_Permissions"),
                Some("bypassPermissions"),
            ),
            ("codex", None, None),
        ] {
            let agent = written(kind, "Medium", mode);
            let called = agent_for_call(&agent, &args, values()).expect("the call lowers");
            let read = |key: &str| called.settings.opt_scalar(key);
            assert_eq!(read("model"), Some("claude-opus-5 — 日本 ✓"), "{kind}");
            assert_eq!(read("effort"), Some("high"), "{kind}");
            assert_eq!(read("permission_mode"), spelled, "{kind}");
            assert_eq!(read("session"), Some("shared"), "{kind}");
            assert_eq!(called.timeout, Duration::from_millis(50), "{kind}");
            assert_eq!(
                called.settings.entries().len(),
                agent.settings.entries().len(),
                "one entry per key"
            );
            assert_eq!((&called.name, &called.skills), (&agent.name, &agent.skills));
            // The agent itself is unchanged, for the next call.
            assert_eq!(agent, written(kind, "Medium", mode), "{kind}");
        }

        // A lone `timeout` leaves the settings as they were, a plugin kind's sent ones too.
        let scribe = Kind::Plugin {
            install: "@test/scribe".into(),
            kind: "scribe".into(),
        };
        let agent = Lowering::default().agent(&agent_of(
            &scribe,
            vec![set("model", Val(text("scribe-2")))],
        ));
        let timeout = [made_arg("timeout", false)];
        let called = agent_for_call(&agent, &timeout, vec![Value::Duration(300_000)])
            .expect("the call lowers");
        assert_eq!(called.timeout, Duration::from_secs(300));
        assert_eq!(
            (&called.settings, &called.plugin_settings),
            (&agent.settings, &agent.plugin_settings)
        );
        assert_eq!(
            agent_for_call(&agent, &timeout, vec![Value::Duration(-1)]),
            Err("timeout: a deadline cannot be negative".to_owned())
        );
    }

    #[test]
    fn an_agent_made_with_a_negative_timeout_is_refused_in_words() {
        let claude = declared("claude");
        let agent = agent_of(
            &claude,
            vec![set("timeout", ir::SettingValue::Value(Value::Duration(-1)))],
        );
        assert_eq!(
            lower_agent(&agent),
            Err("timeout: a deadline cannot be negative".to_owned())
        );
    }

    #[test]
    fn written_trigger_key_inverts_the_lowering_rename() {
        assert_eq!(written_trigger_key("fswatch", "glob"), "match");
        assert_eq!(written_trigger_key("webhook", "id"), "secret");
        // A key both spellings share, and a renamed key on a kind that keeps it.
        assert_eq!(written_trigger_key("fswatch", "paths"), "paths");
        assert_eq!(written_trigger_key("interval", "glob"), "glob");
        // Every rename round-trips, so the two directions cannot drift apart.
        for (kind, written, model) in TRIGGER_KEYS {
            assert_eq!(model_trigger_key(kind, written), model, "{kind} {written}");
            assert_eq!(
                written_trigger_key(kind, model_trigger_key(kind, written)),
                written,
                "{kind} {written}"
            );
        }
    }

    #[test]
    fn values_take_the_models_atom_shapes() {
        let list = |items: Vec<Value>| ir::SettingValue::Value(Value::List(items));
        let text = |t: &str| Value::Str(t.into());
        assert_eq!(
            scalar(&ir::SettingValue::Value(Value::Duration(90 * 60_000))),
            Some(SettingsValue::Scalar("90m".into()))
        );
        assert_eq!(
            scalar(&list(vec![text("日本語 ツール")])),
            Some(SettingsValue::Scalar("日本語 ツール".into()))
        );
        assert_eq!(
            scalar(&list(vec![text("Edit"), text("Bash(git push *)")])),
            Some(SettingsValue::List(vec![
                "Edit".into(),
                "Bash(git push *)".into()
            ]))
        );
        assert_eq!(
            scalar(&list(Vec::new())),
            Some(SettingsValue::List(Vec::new()))
        );
        assert_eq!(
            scalar(&ir::SettingValue::Jitter(
                Value::Duration(120_000),
                Value::Duration(180_000)
            )),
            Some(SettingsValue::Scalar("2m~3m".into()))
        );
        assert_eq!(
            scalar(&ir::SettingValue::Value(Value::Bool(false))),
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
                    value: Some(atoms_value(atoms.iter().map(ToString::to_string).collect())),
                    block: None,
                })
                .collect(),
        )
    }

    #[test]
    fn every_sandbox_binds_the_scratch_dir_once() {
        // Appended to what was written, one path or several…
        let one = bind_scratch(
            &tree_of(&[("network", &["off"]), ("read_write", &["/srv/リポ"])]),
            9,
        );
        assert_eq!(
            one,
            tree_of(&[
                ("network", &["off"]),
                ("read_write", &["/srv/リポ", SCRATCH_BIND]),
            ])
        );
        let many = bind_scratch(&tree_of(&[("read_write", &["/a", "/b c"])]), 9);
        assert_eq!(many.list("read_write"), ["/a", "/b c", SCRATCH_BIND]);
        // …its own entry when none is written, and never twice.
        let none = bind_scratch(&tree_of(&[("read_only", &["/usr/"])]), 9);
        assert_eq!(none.opt_scalar("read_write"), Some(SCRATCH_BIND));
        assert_eq!(none.line_of("read_write"), 9);
        assert_eq!(bind_scratch(&none, 9), none);
    }

    #[test]
    fn session_words_become_the_key_a_worker_keeps() {
        let session = |word: &str| {
            session_key(&tree_of(&[("model", &["opus"]), ("session", &[word])]))
                .opt_scalar("session")
                .map(str::to_owned)
        };
        assert_eq!(session("Fresh"), None);
        assert_eq!(session("Per_Item").as_deref(), Some(ITEM_SESSION));
        assert_eq!(session("Shared").as_deref(), Some("shared"));
        let kept = session_key(&tree_of(&[("model", &["opus"]), ("session", &["Fresh"])]));
        assert_eq!(kept, tree_of(&[("model", &["opus"])]));
    }

    #[test]
    fn a_shared_session_keeps_its_lowercase_key() {
        // `session Shared` is written in Ada_Case but keys the conversation `shared`, so a
        // conversation id is the one it was before the word was recased.
        let lowered = session_key(&tree_of(&[("model", &["opus"]), ("session", &["Shared"])]));
        assert_eq!(
            lowered,
            tree_of(&[("model", &["opus"]), ("session", &["shared"])])
        );
    }

    #[test]
    fn what_the_late_binder_would_misread_is_an_error() {
        let literal = ir::SettingValue::Value(Value::Str("keep @{run:name} literal".into()));
        let (entry_of, errors) = entry(&literal);
        assert_eq!(entry_of, None);
        assert_eq!(
            errors[0].to_string(),
            "daemon.afk:7: key: the text \"keep @{run:name} literal\" holds @{run:, which the runtime would read as a run reference"
        );
    }

    #[test]
    fn a_word_lowers_by_its_declarations_spelling() {
        let Kind::Agent(claude) = declared("claude") else {
            unreachable!("a declared kind");
        };
        assert_eq!(
            lowered_word(Some(claude), "Bypass_Permissions"),
            "bypassPermissions"
        );
        assert_eq!(lowered_word(Some(claude), "Dont_Ask"), "dontAsk");
        assert_eq!(lowered_word(Some(claude), "High"), "high");
        assert_eq!(
            lowered_word(None, "Dont_Ask"),
            "Dont_Ask",
            "a plugin's word is its own"
        );
    }

    #[test]
    fn a_definition_carries_the_file_it_was_declared_in() {
        let service_src = |name: &str| {
            format!(
                "{name} :: service(interval) {{\n  every 1m\n  on_run proc(run: afkd.Run) {{\n    $ true\n  }}\n}}\n"
            )
        };
        let root = format!(
            "import \"afkd\"; import \"svc:interval\"; import \"ai:claude\"; import \"workers\"\n\n\
             lead :: agent(claude) {{ model \"opus\" }}\n\n{}",
            service_src("watch")
        );
        let package = format!(
            "import \"afkd\"; import \"svc:interval\"; import \"ai:claude\"\n\n\
             helper :: agent(claude) {{ model \"sonnet\" }}\n\n{}",
            service_src("batch")
        );
        let config = crate::testload::config(&[
            ("daemon.afk", root.as_str()),
            ("workers/workers.afk", package.as_str()),
        ]);
        let agent_file = |name: &str| {
            let agent = config.agents.iter().find(|a| a.name == name);
            agent.unwrap_or_else(|| panic!("agent {name}")).file.clone()
        };
        let service_file = |name: &str| {
            let service = config.services.iter().find(|s| s.name == name);
            service
                .unwrap_or_else(|| panic!("service {name}"))
                .file
                .clone()
        };
        assert!(agent_file("lead").ends_with("daemon.afk"));
        assert!(service_file("watch").ends_with("daemon.afk"));
        assert!(agent_file("workers.helper").ends_with("workers/workers.afk"));
        assert!(service_file("workers.batch").ends_with("workers/workers.afk"));
    }
}
