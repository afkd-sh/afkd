//! The vendor-aware factory wiring: the `kind → provider` registry, the vendor-blind worker
//! router, and the per-vendor factories that validate a service's settings and build its
//! worker or trigger. The one place that names Claude and Codex; an upstream integration
//! arrives as an installed plugin instead.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use afkd_drive::spine::UnitTrigger;
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::fswatch::EventKind;
use afkd_engine::readiness::HostRequirement;
use afkd_engine::schedule::{
    DailySchedule, DayTarget, HourlySchedule, MonthlySchedule, Nth, OrdinalDay, Schedule,
};
use afkd_engine::step::Body;
use afkd_engine::sync::{lock, StopToken};
use afkd_engine::trigger::{CalendarTrigger, IntervalTrigger, ManualTrigger, Trigger};
use afkd_engine::wallclock::Weekday;
use afkd_engine::watch::{WatchFilter, WatchTrigger};
use afkd_engine::webhook::WebhookTrigger;
use afkd_engine::webhooksource::{DeliveryOutcome, WebhookSource};
use afkd_engine::worker::{RunOutcome, Worker, WorkerError, WorkerTask};
use afkd_lang::{
    daily_config, fswatch_config, hourly_config, monthly_config, webhook_config, Agent, Config,
    ConfigError, DayTargetToken, EventKindToken, Finding, OrdinalDayToken, OrdinalToken,
    PluginShape, SettingsError, SettingsSchema, SettingsTree,
};
use afkd_system::{ChildProcessGroups, LazyFsWatch, SystemClock, SystemWallClock, WebhookRegistry};

use crate::companion::CompanionSpec;
use crate::{
    DAILY_KIND, FSWATCH_KIND, HOURLY_KIND, INTERVAL_KIND, MANUAL_KIND, MONTHLY_KIND, WEBHOOK_KIND,
};
use afkd_plugin_host::pluginaction::typed_settings;
use afkd_plugin_host::plugincall::ProviderSettings;
use afkd_plugin_host::plugins::{PluginKind, Plugins, PluginsRoot};
use afkd_plugin_host::plugintrigger::{
    unit_ephemeral_scratch, PluginSpine, PluginTrigger, PluginUnits,
};
use afkd_plugin_host::pluginworker::{AgentSettings, PluginWorker};

/// Builds the worker for one `worker_kind`'s agents, with the host requirements it declares.
/// The requirements are gathered here, while the
/// concrete type is still known: a boxed `dyn Worker` cannot be asked.
type WorkerFactory = fn(&[&Agent], &Arc<ChildProcessGroups>) -> Result<BuiltWorker, ConfigError>;

/// One worker factory's output: the worker and its host requirements.
type BuiltWorker = (Box<dyn Worker + Send + Sync>, Vec<HostRequirement>);

/// The assembled router: the shared worker and the de-duplicated host requirements.
type BuiltRouter = (Arc<dyn Worker + Send + Sync>, Vec<HostRequirement>);

/// Builds a trigger from its settings and its service context.
pub(crate) type TriggerFactory =
    fn(&SettingsTree, &ServiceCtx, &Arc<ChildProcessGroups>) -> Result<BuiltTrigger, ConfigError>;

/// A constructed trigger, and whether it prepares its own scratch directory, as a plugin
/// trigger does.
pub(crate) struct BuiltTrigger {
    // An `Arc`, so the supervisor can re-arm the service on a fresh thread after a stop.
    pub(crate) trigger: Arc<dyn Trigger + Send + Sync>,
    pub(crate) prepares_scratch: bool,
    /// Whether this is the `manual` trigger, so an on-demand run's id carries `-m`.
    pub(crate) manual: bool,
    /// Whether this trigger claims a unit and so exports `@{run:thread}`: a plugin trigger's
    /// does, the keyless ones not. Read by the load-time check that refuses a
    /// `@{run:thread}` an unclaiming service could reach.
    pub(crate) provides_claim: bool,
}

/// The per-service context a trigger factory needs: the working location and scratch root,
/// and the service's log sink, so a trigger's own diagnostics reach `run.log` and the
/// attached clients like every other line.
pub(crate) struct ServiceCtx {
    pub(crate) root: PathBuf,
    pub(crate) scratch_root: PathBuf,
    /// The service's name, for its claim and due journals and a plugin trigger's spine.
    pub(crate) service_name: String,
    /// Every service this daemon runs, instance suffixes stripped, for a claim-bearing
    /// plugin to tell a sibling from one the config no longer runs. Shared, one per build.
    pub(crate) service_roster: Arc<[String]>,
    /// The service's log sink, shared with the runner + supervisor fault path.
    pub(crate) sink: Arc<dyn afkd_engine::log::LogSink>,
    /// The service's report handle: observer-bound on a supervised run, a no-op on the
    /// hermetic `validate` and `doctor` build.
    pub(crate) report: afkd_engine::report::ReportHandle,
    /// The civil clock a plugin trigger names its run dirs against, the sink's own, so a dir
    /// name and its log stamps read one instant.
    pub(crate) naming_clock: Arc<dyn afkd_engine::logclock::LogClock>,
    /// The per-run file-log tee a plugin trigger installs each `run.log` into; `None` on the
    /// hermetic build.
    pub(crate) run_log: Option<Arc<afkd_engine::log::RunFileTee>>,
    /// The per-run trace sink a plugin trigger arms each `trace.jsonl` on, the same one the
    /// service's `TraceHandle` fans to; `None` on the hermetic build.
    pub(crate) trace_sink: Option<Arc<afkd_engine::log::JsonlTraceSink>>,
    /// Whether a `webhook` trigger binds the shared inbound server; never on the hermetic
    /// build.
    pub(crate) webhook_bind: bool,
    /// The lane this service joined, if any. Read only by the plugin trigger: it claims
    /// remotely before the runner, so it must hold the lane from above the poll, which is where
    /// a poller's place in the line is decided. `None` on the hermetic build.
    pub(crate) queue: Option<afkd_engine::queue::Lane>,
    /// The temp base a `persist_runs false` plugin trigger mints its scratch under.
    pub(crate) ephemeral_scratch_root: Option<PathBuf>,
}

/// The claim-journal binding for `ctx`'s service, or `None` off the headless run.
fn claim_tracker(ctx: &ServiceCtx) -> Option<afkd_engine::claimjournal::ClaimTracker> {
    crate::claims::current_claim_journal().map(|journal| {
        afkd_engine::claimjournal::ClaimTracker::new(journal, ctx.service_name.clone())
    })
}

/// The due-journal binding for a `run_missed` service, or `None`; copies keep their own records.
fn due_tracker(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    kind: &'static str,
) -> Result<Option<afkd_engine::duejournal::DueTracker>, ConfigError> {
    if !settings
        .bool("run_missed")
        .map_err(|e| invalid_setting(kind, e))?
    {
        return Ok(None);
    }
    Ok(crate::current_due_journal()
        .map(|journal| afkd_engine::duejournal::DueTracker::new(journal, ctx.service_name.clone())))
}

/// How a kind is provided: a compiled-in factory or an installed plugin. A plugin kind is
/// spelled `<install>.<kind>`, which no built-in is.
pub(crate) enum TriggerProvision<'a> {
    /// A compiled-in provider: its factory.
    Builtin(TriggerFactory),
    /// An installed plugin: the manifest's declaration for this kind.
    Plugin(&'a PluginKind),
}

/// [`TriggerProvision`]'s worker twin.
pub(crate) enum WorkerProvision<'a> {
    /// A compiled-in provider: its factory.
    Builtin(WorkerFactory),
    /// An installed plugin: the manifest's declaration for this kind.
    Plugin(&'a PluginKind),
}

/// The `kind → provider` map: the compiled-in factories and the installed plugin tier. The
/// tier is carried, never rediscovered, so no build reads the filesystem; [`Self::builtin`]
/// carries an empty one, so tests are plugin-free by construction.
#[derive(Debug)]
pub struct ProviderRegistry {
    workers: HashMap<&'static str, WorkerFactory>,
    triggers: HashMap<&'static str, TriggerFactory>,
    pub(crate) plugins: Plugins,
}

impl ProviderRegistry {
    /// The compiled-in registry, with no plugins.
    pub fn builtin() -> Self {
        let mut workers: HashMap<&'static str, WorkerFactory> = HashMap::new();
        workers.insert(afkd_claude::WORKER_KIND, claude_worker_factory);
        workers.insert(afkd_codex::WORKER_KIND, codex_worker_factory);

        let mut triggers: HashMap<&'static str, TriggerFactory> = HashMap::new();
        triggers.insert(INTERVAL_KIND, interval_trigger_factory);
        triggers.insert(DAILY_KIND, daily_trigger_factory);
        triggers.insert(HOURLY_KIND, hourly_trigger_factory);
        triggers.insert(MONTHLY_KIND, monthly_trigger_factory);
        triggers.insert(FSWATCH_KIND, fswatch_trigger_factory);
        triggers.insert(WEBHOOK_KIND, webhook_trigger_factory);
        triggers.insert(MANUAL_KIND, manual_trigger_factory);

        Self {
            workers,
            triggers,
            plugins: Plugins::default(),
        }
    }

    /// The compiled-in registry plus a loaded plugin tier.
    pub(crate) fn with_plugins(plugins: Plugins) -> Self {
        Self {
            plugins,
            ..Self::builtin()
        }
    }

    /// Discovers what is installed here, every manifest fault a located [`Finding`]:
    /// `validate`'s constructor. Every plugin that did load is held.
    #[must_use]
    pub fn installed() -> (Self, Vec<Finding>) {
        Self::from_root(&PluginsRoot::installed())
    }

    /// [`Self::installed`]'s first-fault twin, for `doctor`, the run and the daemon.
    ///
    /// # Errors
    ///
    /// Returns the first [`ConfigError`] the discovery of the installed plugins raised.
    pub fn installed_strict() -> Result<Self, ConfigError> {
        Self::from_root_strict(&PluginsRoot::installed())
    }

    /// Discovers what is under `root`, every manifest fault a located [`Finding`]. Every
    /// plugin that did load is held.
    #[must_use]
    pub(crate) fn from_root(root: &PluginsRoot) -> (Self, Vec<Finding>) {
        let (plugins, faults) = root.discover();
        let findings = faults
            .into_iter()
            .map(|error| Finding {
                file: manifest_path_of(&error),
                error,
            })
            .collect();
        (Self::with_plugins(plugins), findings)
    }

    /// [`Self::from_root`]'s first-fault twin.
    ///
    /// # Errors
    ///
    /// Returns the first [`ConfigError`] the discovery under `root` raised.
    pub(crate) fn from_root_strict(root: &PluginsRoot) -> Result<Self, ConfigError> {
        let (plugins, faults) = root.discover();
        match faults.into_iter().next() {
            Some(fault) => Err(fault),
            None => Ok(Self::with_plugins(plugins)),
        }
    }

    /// The provider for worker kind `kind`.
    fn worker(&self, kind: &str) -> Option<WorkerProvision<'_>> {
        match self.workers.get(kind).copied() {
            Some(factory) => Some(WorkerProvision::Builtin(factory)),
            None => self.plugins.worker(kind).map(WorkerProvision::Plugin),
        }
    }

    /// The provider for trigger kind `kind`.
    pub(crate) fn trigger(&self, kind: &str) -> Option<TriggerProvision<'_>> {
        match self.triggers.get(kind).copied() {
            Some(factory) => Some(TriggerProvision::Builtin(factory)),
            None => self.plugins.trigger(kind).map(TriggerProvision::Plugin),
        }
    }

    /// This registry with `kind`'s factory replaced, so a test sees the [`ServiceCtx`].
    #[cfg(test)]
    pub(crate) fn with_trigger(mut self, kind: &'static str, factory: TriggerFactory) -> Self {
        self.triggers.insert(kind, factory);
        self
    }

    /// The compiled-in worker kinds, sorted, for a "did you mean" hint.
    pub(crate) fn worker_kinds(&self) -> Vec<&str> {
        let mut kinds: Vec<&str> = self.workers.keys().copied().collect();
        kinds.sort_unstable();
        kinds
    }

    /// The compiled-in trigger kinds, sorted.
    pub(crate) fn trigger_kinds(&self) -> Vec<&str> {
        let mut kinds: Vec<&str> = self.triggers.keys().copied().collect();
        kinds.sort_unstable();
        kinds
    }
}

/// The manifest path a discovery fault locates at.
fn manifest_path_of(error: &ConfigError) -> PathBuf {
    match error {
        ConfigError::PluginManifest { path, .. } => path.clone(),
        _ => PathBuf::new(),
    }
}

/// The duration-typed settings keys per kind, so a reload compares `every "1m"` against
/// `every "60s"` by value. A kind reading none says `&[]`; a test keeps this in step with the
/// registry.
const TRIGGER_DURATION_KEYS: &[(&str, &[&str])] = &[
    (INTERVAL_KIND, afkd_lang::INTERVAL_DURATION_KEYS),
    (FSWATCH_KIND, afkd_lang::FSWATCH_DURATION_KEYS),
    // Times of day, weekdays, an address and a secret id: no duration.
    (DAILY_KIND, &[]),
    (HOURLY_KIND, &[]),
    (MONTHLY_KIND, &[]),
    (WEBHOOK_KIND, &[]),
    (MANUAL_KIND, &[]),
];

/// The worker half: an agent's `timeout` is a typed core field, never a setting.
const WORKER_DURATION_KEYS: &[(&str, &[&str])] = &[
    (afkd_claude::WORKER_KIND, afkd_claude::DURATION_KEYS),
    (afkd_codex::WORKER_KIND, afkd_codex::DURATION_KEYS),
];

/// The production [`SettingsSchema`]: `&'static` data, which lets
/// [`reconcile`](crate::reconcile::reconcile) take a schema and stay pure.
pub(crate) struct BuiltinSchema;

impl SettingsSchema for BuiltinSchema {
    fn trigger_duration_keys(&self, kind: &str) -> &[&str] {
        lookup(TRIGGER_DURATION_KEYS, kind)
    }

    fn worker_duration_keys(&self, worker_kind: &str) -> &[&str] {
        // An agent's empty `worker_kind` defaults in the app, not the core.
        let kind = if worker_kind.is_empty() {
            crate::DEFAULT_WORKER_KIND
        } else {
            worker_kind
        };
        lookup(WORKER_DURATION_KEYS, kind)
    }
}

/// The declaration for `kind`, `&[]` for an unregistered one.
fn lookup(table: &'static [(&str, &[&str])], kind: &str) -> &'static [&'static str] {
    table
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or(&[], |(_, keys)| *keys)
}

/// Resolves every installed companion into the spec the daemon runs it by, its settings typed
/// by the manifest's `[config]` schema, so the supervisor never learns what a registry is. Each
/// is named as its configuration lists it, `develop/@acme/webui` on a daemon running several, so
/// two configurations that install one companion run one child each. The reload's whole diff is
/// over these; settings are typed values, so `refresh 1m` and `refresh 60s` do not bounce a
/// child.
pub(crate) fn companion_specs(providers: &ProviderRegistry, config: &Config) -> Vec<CompanionSpec> {
    // Each companion was listed from this registry, so every one resolves; the skip only keeps
    // the fold total.
    config
        .companions
        .iter()
        .filter_map(|companion| {
            let installed = providers
                .plugins
                .installed_by_install_name(afkd_lang::unqualified(&companion.install))?;
            if installed.shape != PluginShape::Companion {
                return None;
            }
            Some(CompanionSpec {
                name: companion.install.clone(),
                exec: installed.exec.clone()?,
                dir: installed.dir.clone(),
                proto: installed.proto,
                settings: typed_settings(installed.schema.config.as_ref(), &companion.settings),
                state_dir: installed.state_dir.clone(),
            })
        })
        .collect()
}

/// Each provider's settings file as the JSON its call children are sent, by install name under
/// its configuration, `develop/@acme/kanban` on a daemon running several, typed like a
/// companion's. A provider with no `[config]` has no entry and sends `{}`. Read at boot and on
/// every applied reload.
pub(crate) fn provider_settings(
    providers: &ProviderRegistry,
    config: &Config,
) -> BTreeMap<String, serde_json::Value> {
    config
        .provider_configs
        .iter()
        .filter_map(|entry| {
            let installed = providers
                .plugins
                .installed_by_install_name(afkd_lang::unqualified(&entry.install))?;
            if installed.shape != PluginShape::Provider {
                return None;
            }
            let settings = typed_settings(installed.schema.config.as_ref(), &entry.settings);
            Some((entry.install.clone(), settings))
        })
        .collect()
}

/// The plugins each configuration of `config` imports, by install name under its configuration,
/// `develop/@acme/kanban` on a daemon running several: what a jailed body's plugin request is
/// resolved against. Read at boot and on every applied reload, as [`provider_settings`] is.
pub(crate) fn plugin_imports(config: &Config) -> BTreeSet<String> {
    config.plugin_imports.iter().cloned().collect()
}

/// Builds the trigger for a plugin kind: the unit-drive spine over the plugin's executable,
/// with the service's trigger hooks. It claims a unit and prepares scratch, writing each work
/// item's files as every claim-bearing spine does. Nothing spawns here: the child starts at
/// the first poll, so `validate` and `doctor`, which build through this path, never run a
/// stranger's binary.
pub(crate) fn plugin_trigger_factory(
    decl: &PluginKind,
    settings: &SettingsTree,
    hooks: &[(String, Body)],
    ctx: &ServiceCtx,
    process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let spine = PluginSpine::new(
        decl,
        settings,
        hooks,
        &ctx.root,
        &ctx.service_name,
        &ctx.service_roster,
        Arc::clone(&ctx.sink),
        process_groups,
    )
    .map_err(|e| invalid_setting(&decl.kind, e))?;
    let trigger = UnitTrigger::<PluginUnits>::new((), &spine, &ctx.root, ctx.scratch_root.clone())
        // The free-space floor gates this claim-bearing trigger only.
        .with_sink(Arc::clone(&ctx.sink))
        .with_report(ctx.report.clone())
        .with_naming_clock(Arc::clone(&ctx.naming_clock))
        .with_run_log(ctx.run_log.clone())
        .with_trace_sink(ctx.trace_sink.clone())
        .with_claim_journal(claim_tracker(ctx))
        .with_queue(ctx.queue.clone())
        .with_ephemeral_scratch(unit_ephemeral_scratch(ctx.ephemeral_scratch_root.clone()))
        .with_space_probe(Some(Arc::new(afkd_system::fs::free_bytes)));
    Ok(BuiltTrigger {
        trigger: Arc::new(PluginTrigger::new(trigger)),
        prepares_scratch: true,
        manual: false,
        provides_claim: true,
    })
}

/// The vendor-blind worker router: dispatches a [`WorkerTask`] by its `worker_kind`.
struct WorkerRouter {
    workers: HashMap<String, Box<dyn Worker + Send + Sync>>,
}

impl Worker for WorkerRouter {
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        match self.workers.get(&task.worker_kind) {
            Some(worker) => worker.run(task),
            // Unreachable: every agent's kind was validated at wiring.
            None => Ok(RunOutcome::no_reply()),
        }
    }

    fn blank_reply_fields(&self, worker_kind: &str) -> BTreeMap<String, afkd_lang::Value> {
        self.workers
            .get(worker_kind)
            .map_or_default(|worker| worker.blank_reply_fields(worker_kind))
    }

    /// Routes a jailed body's task as [`run`](Worker::run) does, to the worker its kind
    /// names, with the record and the tool server's directory the daemon admitted.
    fn run_jailed(
        &self,
        task: &WorkerTask,
        record: &RunContext,
        tools_dir: Option<&std::path::Path>,
    ) -> Result<RunOutcome, WorkerError> {
        match self.workers.get(&task.worker_kind) {
            Some(worker) => worker.run_jailed(task, record, tools_dir),
            // Unreachable, as for `run`.
            None => Ok(RunOutcome::no_reply()),
        }
    }

    fn runs_in_daemon(&self, worker_kind: &str) -> bool {
        self.workers
            .get(worker_kind)
            .is_some_and(|worker| worker.runs_in_daemon(worker_kind))
    }
}

/// The Claude worker's factory: validate the agents' settings and take the host requirements
/// while the concrete type is still known.
fn claude_worker_factory(
    agents: &[&Agent],
    process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltWorker, ConfigError> {
    use afkd_engine::readiness::DeclaresHostNeeds;
    let worker = afkd_claude::build_worker(agents, Arc::clone(process_groups))
        .map_err(|e| invalid_setting(afkd_claude::WORKER_KIND, e))?;
    let requirements = worker.host_requirements();
    Ok((Box::new(worker), requirements))
}

/// The Codex worker's factory, as Claude's. It resolves the session map itself, since the
/// factory signature takes no extra argument; a home that will not resolve means every
/// conversation cold-starts, and the hermetic build never runs an agent to read it.
fn codex_worker_factory(
    agents: &[&Agent],
    process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltWorker, ConfigError> {
    use afkd_engine::readiness::DeclaresHostNeeds;
    let worker = afkd_codex::build_worker(
        agents,
        Arc::clone(process_groups),
        afkd_wire::paths::state_path(afkd_wire::paths::CODEX_SESSIONS_FILENAME).ok(),
    )
    .map_err(|e| invalid_setting(afkd_codex::WORKER_KIND, e))?;
    let requirements = worker.host_requirements();
    Ok((Box::new(worker), requirements))
}

/// The interval trigger's factory: `every`, a duration or a `2m~3m` range sampled per cycle.
fn interval_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let every = settings
        .duration_spec("every")
        .map_err(|e| invalid_setting(INTERVAL_KIND, e))?;
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    let mut trigger = IntervalTrigger::new(every, base).with_report(ctx.report.clone());
    if let Some(due) = due_tracker(settings, ctx, INTERVAL_KIND)? {
        trigger = trigger.with_due(due);
    }
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: false,
        manual: false,
        provides_claim: false,
    })
}

/// The `daily` trigger's factory, wired to the real [`SystemWallClock`]: the composition root
/// is the one place the system calendar is named.
fn daily_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = daily_config(settings).map_err(|e| invalid_setting(DAILY_KIND, e))?;
    let schedule = Schedule::Daily(DailySchedule::new(
        cfg.at,
        days_to_weekdays(&cfg.days),
        cfg.timezone,
    ));
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    let mut trigger = CalendarTrigger::new(schedule, Box::new(SystemWallClock), base)
        .with_report(ctx.report.clone());
    if let Some(due) = due_tracker(settings, ctx, DAILY_KIND)? {
        trigger = trigger.with_due(due);
    }
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: false,
        manual: false,
        provides_claim: false,
    })
}

/// The `hourly` trigger's factory.
fn hourly_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = hourly_config(settings).map_err(|e| invalid_setting(HOURLY_KIND, e))?;
    let schedule = Schedule::Hourly(HourlySchedule::new(
        cfg.at,
        cfg.between,
        days_to_weekdays(&cfg.days),
        cfg.timezone,
    ));
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    let mut trigger = CalendarTrigger::new(schedule, Box::new(SystemWallClock), base)
        .with_report(ctx.report.clone());
    if let Some(due) = due_tracker(settings, ctx, HOURLY_KIND)? {
        trigger = trigger.with_due(due);
    }
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: false,
        manual: false,
        provides_claim: false,
    })
}

/// The `monthly` trigger's factory. A `day` past 28, or a `fifth-<weekday>`, is accepted as
/// written: a month that lacks it is skipped, which `afkd lint` reports.
fn monthly_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = monthly_config(settings).map_err(|e| invalid_setting(MONTHLY_KIND, e))?;
    let ordinals = ordinal_days(&cfg.ordinals);
    let schedule = Schedule::Monthly(MonthlySchedule::new(
        cfg.at,
        cfg.days,
        cfg.last,
        ordinals,
        cfg.timezone,
    ));
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    let mut trigger = CalendarTrigger::new(schedule, Box::new(SystemWallClock), base)
        .with_report(ctx.report.clone());
    if let Some(due) = due_tracker(settings, ctx, MONTHLY_KIND)? {
        trigger = trigger.with_due(due);
    }
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: false,
        manual: false,
        provides_claim: false,
    })
}

/// The `fswatch` trigger's factory: the watched roots are the service root joined with each
/// `paths` entry, an absolute one used as written, and the filter anchors there, so `glob` is
/// relative to `paths`. A file entry is watched through its directory, so a rename-over save
/// keeps the watch. The source is lazy: the OS watch, and the absent-root check, happen at arm
/// time, keeping `validate` hermetic; a watch that cannot arm crashes the service.
fn fswatch_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = fswatch_config(settings).map_err(|e| invalid_setting(FSWATCH_KIND, e))?;
    let roots: Vec<PathBuf> = cfg.paths.iter().map(|p| ctx.root.join(p)).collect();
    // `roots` moves into the adapter below.
    let filter = WatchFilter::new(
        cfg.events.iter().copied().map(event_kind).collect(),
        cfg.glob,
        cfg.ignore,
        roots.clone(),
    );
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    // An arm failure ends the drive as a fault, which the supervisor reports on the card.
    let trigger = WatchTrigger::new(
        Box::new(LazyFsWatch::new(roots)),
        filter,
        cfg.debounce,
        Arc::new(SystemClock),
        base,
    );
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: false,
        manual: false,
        provides_claim: false,
    })
}

/// The `manual` trigger's factory: runs only on the operator's `t`, with no settings.
#[expect(
    clippy::unnecessary_wraps,
    reason = "the trigger factory table's fn type fixes the `Result`, as every factory's"
)]
fn manual_trigger_factory(
    _settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    Ok(BuiltTrigger {
        trigger: Arc::new(ManualTrigger::new(base)),
        prepares_scratch: false,
        manual: true,
        provides_claim: false,
    })
}

/// The default loopback address the shared webhook server binds without a `listen`. TLS and
/// public exposure stay the operator's reverse proxy.
const DEFAULT_WEBHOOK_LISTEN: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8787));

/// Process-wide shared webhook servers by bind address: triggers on one address share one
/// port, routed by id, and a reload reuses the bound server. A reload registers every id it
/// rebuilds before the reconcile decides which to keep, so ids are refcounted. Socket-free
/// until first arm; entries live for the process.
fn webhook_registries() -> &'static Mutex<HashMap<SocketAddr, Arc<WebhookRegistry>>> {
    static REGISTRIES: OnceLock<Mutex<HashMap<SocketAddr, Arc<WebhookRegistry>>>> = OnceLock::new();
    REGISTRIES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The shared [`WebhookRegistry`] for `addr`, created socket-free on first request. A failed
/// bind faults the services depending on it, so it needs no sink.
fn shared_webhook_registry(addr: SocketAddr) -> Arc<WebhookRegistry> {
    let mut map = lock(webhook_registries());
    Arc::clone(
        map.entry(addr)
            .or_insert_with(|| WebhookRegistry::new(addr)),
    )
}

/// The route a `webhook` trigger's `settings` register on the shared server, its bind address
/// and its id, as [`webhook_trigger_factory`] resolves them; `None` for settings that do not
/// validate, which the factory refuses.
pub(crate) fn webhook_route(settings: &SettingsTree) -> Option<(SocketAddr, String)> {
    let cfg = webhook_config(settings).ok()?;
    Some((cfg.listen.unwrap_or(DEFAULT_WEBHOOK_LISTEN), cfg.id))
}

/// A [`WebhookSource`] that blocks until `stop`: the hermetic build's, so a webhook trigger
/// can be constructed, its settings checked, without binding a socket.
struct DetachedWebhookSource;

impl WebhookSource for DetachedWebhookSource {
    fn next_delivery(&self, stop: &StopToken) -> DeliveryOutcome {
        while !stop.is_stopped() {
            stop.wait_timeout(Duration::from_millis(50));
        }
        DeliveryOutcome::Interrupted
    }
}

/// The `webhook` trigger's factory: resolve the bind address, which [`webhook_config`]
/// validates on every path. On the run path the `secret`, lowered to `id`, registers against
/// the shared server, the secret being the capability. A short secret is an `afkd lint`
/// finding, at its span.
fn webhook_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = webhook_config(settings).map_err(|e| invalid_setting(WEBHOOK_KIND, e))?;
    let addr = cfg.listen.unwrap_or(DEFAULT_WEBHOOK_LISTEN);
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    let source: Box<dyn WebhookSource + Send + Sync> = if ctx.webhook_bind {
        shared_webhook_registry(addr).register(&cfg.id)
    } else {
        Box::new(DetachedWebhookSource)
    };
    Ok(BuiltTrigger {
        trigger: Arc::new(WebhookTrigger::new(source, base)),
        prepares_scratch: false,
        manual: false,
        provides_claim: false,
    })
}

/// Lowers the config's [`EventKindToken`] to the engine's [`EventKind`].
fn event_kind(token: EventKindToken) -> EventKind {
    match token {
        EventKindToken::Create => EventKind::Create,
        EventKindToken::Modify => EventKind::Modify,
        EventKindToken::Delete => EventKind::Delete,
    }
}

/// Lowers the config's Monday-first weekday ordinals to the engine's [`Weekday`]; an
/// out-of-range one, which validation prevents, maps to Monday rather than panicking.
fn days_to_weekdays(days: &[u8]) -> Vec<Weekday> {
    days.iter()
        .map(|&d| match d {
            1 => Weekday::Tue,
            2 => Weekday::Wed,
            3 => Weekday::Thu,
            4 => Weekday::Fri,
            5 => Weekday::Sat,
            6 => Weekday::Sun,
            // `0`, and the out-of-range ordinal validation prevents.
            _ => Weekday::Mon,
        })
        .collect()
}

/// Lowers the config's [`OrdinalDayToken`]s to the engine's [`OrdinalDay`]s.
fn ordinal_days(ordinals: &[OrdinalDayToken]) -> Vec<OrdinalDay> {
    ordinals
        .iter()
        .map(|o| OrdinalDay {
            nth: match o.ordinal {
                OrdinalToken::First => Nth::First,
                OrdinalToken::Second => Nth::Second,
                OrdinalToken::Third => Nth::Third,
                OrdinalToken::Fourth => Nth::Fourth,
                OrdinalToken::Fifth => Nth::Fifth,
                OrdinalToken::Last => Nth::Last,
            },
            target: match o.target {
                DayTargetToken::Named(weekday) => DayTarget::Named(days_to_weekdays(&[weekday])[0]),
                DayTargetToken::Business => DayTarget::Business,
            },
        })
        .collect()
}

/// Maps a provider's [`SettingsError`] to [`ConfigError::InvalidSetting`] under `kind`.
fn invalid_setting(kind: &str, err: SettingsError) -> ConfigError {
    ConfigError::InvalidSetting {
        kind: kind.to_owned(),
        key: err.key,
        line: err.line,
        problem: err.problem,
    }
}

/// Builds the worker router: groups the agents by kind, builds each kind's provider, and routes
/// by kind. Also returns the de-duplicated host requirements, in sorted-kind order.
pub(crate) fn build_worker_router(
    providers: &ProviderRegistry,
    agents: &[Agent],
    process_groups: &Arc<ChildProcessGroups>,
    provider_settings: &Arc<ProviderSettings>,
) -> Result<BuiltRouter, ConfigError> {
    let mut groups: BTreeMap<String, Vec<&Agent>> = BTreeMap::new();
    for agent in agents {
        groups
            .entry(agent.worker_kind.clone())
            .or_default()
            .push(agent);
    }
    let mut workers: HashMap<String, Box<dyn Worker + Send + Sync>> = HashMap::new();
    // `groups` is a BTreeMap, so the probe order is deterministic.
    let mut requirements: Vec<HostRequirement> = Vec::new();
    for (kind, group) in groups {
        let provision = providers
            .worker(&kind)
            .ok_or_else(|| ConfigError::UnknownKind {
                role: "worker".to_owned(),
                suggestion: afkd_lang::nearest_keyword(&kind, &providers.worker_kinds())
                    .map(str::to_owned),
                kind: kind.clone(),
                line: group.first().map_or(0, |a| a.line),
            })?;
        let (worker, reqs): (Box<dyn Worker + Send + Sync>, _) = match provision {
            WorkerProvision::Builtin(factory) => factory(&group, process_groups)?,
            // A plugin kind's blocks were typed by the checker, so they are lowered from those
            // typed values; a manifest declares no host requirement.
            WorkerProvision::Plugin(decl) => {
                let own = afkd_plugin_host::pluginworker::v2_agent_schema(decl);
                let settings = group
                    .iter()
                    .map(|agent| {
                        let json = typed_settings(Some(&own), &agent.plugin_settings);
                        let held = AgentSettings::new(agent.configuration.clone(), json);
                        (agent.name.clone(), held)
                    })
                    .collect();
                (
                    Box::new(
                        PluginWorker::new(decl, settings, Arc::clone(process_groups))
                            .with_imports(Arc::clone(provider_settings)),
                    ),
                    Vec::new(),
                )
            }
        };
        for req in reqs {
            if !requirements.contains(&req) {
                requirements.push(req);
            }
        }
        workers.insert(kind, worker);
    }
    Ok((Arc::new(WorkerRouter { workers }), requirements))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use afkd_lang::ir::SettingValue;
    use afkd_lang::PluginConfig;

    use super::*;

    /// A minimal agent naming `worker_kind` with empty (all-optional) settings — enough
    /// to drive the wiring/routing arms without a live worker.
    fn agent(name: &str, worker_kind: &str, line: usize) -> Agent {
        Agent {
            name: name.to_owned(),
            configuration: None,
            namespace: String::new(),
            line,
            file: PathBuf::new(),
            worker_kind: worker_kind.to_owned(),
            timeout: Duration::from_secs(1),
            skills: Vec::new(),
            settings: SettingsTree::default(),
            plugin_settings: Vec::new(),
            reply: None,
            tools: Vec::new(),
            declared: None,
        }
    }

    /// **No silent widening.** The duration-key tables and the registry are two lists of the
    /// same kinds, so a kind registered without answering "which of your keys is a
    /// duration?" would silently fall through [`lookup`]'s `&[]` and keep the byte-compare —
    /// invisibly. Set equality in both directions: a new kind cannot skip declaring, and a
    /// removed one cannot leave a row behind.
    #[test]
    fn every_registered_kind_declares_its_duration_keys() {
        let providers = ProviderRegistry::builtin();
        let declared = |table: &[(&'static str, &[&str])]| {
            let mut kinds: Vec<&str> = table.iter().map(|(kind, _)| *kind).collect();
            kinds.sort_unstable();
            kinds
        };
        assert_eq!(
            declared(TRIGGER_DURATION_KEYS),
            providers.trigger_kinds(),
            "a trigger kind is registered but declares no duration keys (or vice versa)"
        );
        assert_eq!(declared(WORKER_DURATION_KEYS), providers.worker_kinds());

        // The declarations resolve through the schema, and an unregistered kind — the seam's
        // off-switch — declares nothing.
        assert_eq!(
            BuiltinSchema.trigger_duration_keys(INTERVAL_KIND),
            ["every"]
        );
        assert_eq!(
            BuiltinSchema.trigger_duration_keys(FSWATCH_KIND),
            ["debounce"]
        );
        assert_eq!(
            BuiltinSchema.trigger_duration_keys(MANUAL_KIND),
            [] as [&str; 0]
        );
        assert_eq!(
            BuiltinSchema.trigger_duration_keys("no-such-kind"),
            [] as [&str; 0]
        );
        assert_eq!(
            BuiltinSchema.worker_duration_keys("no-such-kind"),
            [] as [&str; 0]
        );
        // An agent's `worker_kind` is empty until `resolved_agents` defaults it, so the
        // schema resolves the default itself rather than miss the row.
        assert_eq!(
            BuiltinSchema.worker_duration_keys(""),
            BuiltinSchema.worker_duration_keys(crate::DEFAULT_WORKER_KIND)
        );
    }

    /// A registry over a tempdir holding one `provider` (`kanban`), one `companion`
    /// (`webui`) declaring a realistic typed `[config]`, and one `conf-pack` (`notes`), each
    /// placed flat — so a companion's lookup is asserted against a real manifest among the
    /// other two shapes rather than a hand-built record.
    fn registry_with_three_shapes(root: &std::path::Path) -> ProviderRegistry {
        let plant = |dir: &str, body: &str| {
            let home = root.join(dir);
            std::fs::create_dir_all(&home).expect("plugin dir");
            std::fs::write(home.join("afkd-plugin.toml"), body).expect("manifest");
        };
        plant(
            "kanban",
            &afkd_plugin_host::testutil::manifest_v2::kanban_fixture("kanban"),
        );
        plant(
            "webui",
            "name = \"webui\"\nversion = \"0.1.0\"\nproto = 2\nshape = \"companion\"\n\
             source = \"https://github.com/example/afkd-webui\"\nexec = \"webui\"\n\
             \n[[config.setting]]\nname = \"port\"\ntype = \"int\"\nrequired = true\n\
             \n[[config.setting]]\nname = \"refresh\"\ntype = \"duration\"\n\
             \n[[config.setting]]\nname = \"allow\"\ntype = \"list[str]\"\n",
        );
        plant(
            "notes",
            "name = \"notes\"\nversion = \"1.2.0\"\nproto = 2\nshape = \"conf-pack\"\n\
             source = \"https://github.com/example/afkd-notes\"\n",
        );
        let (plugins, faults) = Plugins::load_from(root);
        assert!(faults.is_empty(), "{faults:?}");
        ProviderRegistry::with_plugins(plugins)
    }

    /// A v2 config's companion or provider, `install` with the file values `settings`.
    fn plugin_config(install: &str, settings: &[(&str, SettingValue)]) -> PluginConfig {
        PluginConfig {
            install: install.into(),
            settings: settings
                .iter()
                .map(|(key, value)| (key.to_string(), value.clone()))
                .collect(),
        }
    }

    /// A v2 config runs every installed companion by its install name, its `hello`
    /// settings typed by the manifest's `[config]` schema: the file's values as a proto 2
    /// action's arguments cross, and each unwritten key's default. The file is rich — a
    /// two-item list, a map, a unicode/wide string, an enum word, a bool and a duration —
    /// the shapes the JSON table maps.
    #[test]
    fn companion_specs_runs_every_v2_companion_with_typed_settings() {
        use afkd_lang::{Entries, Value};
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let plant = |dir: &str, body: &str| {
            std::fs::create_dir_all(root.join(dir)).expect("plugin dir");
            std::fs::write(root.join(dir).join("afkd-plugin.toml"), body).expect("manifest");
        };
        plant(
            "@acme/webui",
            "name = \"@acme/webui\"\nversion = \"0.2.0\"\nproto = 2\nshape = \"companion\"\n\
             source = \"/srv/webui\"\nexec = \"bin/webui\"\n\
             [[config.setting]]\nname = \"port\"\ntype = \"int\"\ndefault = 8770\n\
             [[config.setting]]\nname = \"refresh\"\ntype = \"duration\"\ndefault = \"30s\"\n\
             [[config.setting]]\nname = \"allow\"\ntype = \"list[str]\"\n\
             [[config.setting]]\nname = \"limits\"\ntype = \"map[str, int]\"\n\
             [[config.setting]]\nname = \"title\"\ntype = \"str\"\n\
             [[config.setting]]\nname = \"theme\"\ntype = \"enum\"\n\
             values = [\"Dark\", \"Light\"]\ndefault = \"Dark\"\n\
             [[config.setting]]\nname = \"verbose\"\ntype = \"bool\"\n",
        );
        // A proto 2 companion declaring no `[config]`: it runs, and is told nothing.
        plant(
            "@acme/bare",
            "name = \"@acme/bare\"\nversion = \"0.1.0\"\nproto = 2\nshape = \"companion\"\n\
             source = \"/srv/bare\"\nexec = \"bare\"\n",
        );
        let (plugins, faults) = Plugins::load_from(root);
        assert!(faults.is_empty(), "{faults:?}");
        let providers = ProviderRegistry::with_plugins(plugins);

        let text = |t: &str| Value::Str(t.into());
        let written = |refresh: i64| {
            plugin_config(
                "@acme/webui",
                &[
                    ("refresh", SettingValue::Value(Value::Duration(refresh))),
                    (
                        "allow",
                        SettingValue::Value(Value::List(vec![text("10.0.0.1"), text("::1")])),
                    ),
                    (
                        "limits",
                        SettingValue::Value(Value::Map(Entries::from([
                            ("burst".into(), Value::Int(20)),
                            ("rate".into(), Value::Int(5)),
                        ]))),
                    ),
                    ("title", SettingValue::Value(text("監視サービス — afkd"))),
                    ("theme", SettingValue::Word("Light".into())),
                    ("verbose", SettingValue::Value(Value::Bool(true))),
                ],
            )
        };
        let config = Config {
            companions: vec![plugin_config("@acme/bare", &[]), written(60_000)],
            ..Config::default()
        };
        let specs = companion_specs(&providers, &config);
        let [bare, webui] = specs.as_slice() else {
            panic!("two companions: {specs:?}");
        };
        assert_eq!(bare.name, "@acme/bare");
        assert_eq!(bare.settings, serde_json::json!({}));
        assert_eq!(webui.name, "@acme/webui");
        assert_eq!(webui.proto, afkd_plugin_host::plugins::PROTO_V2);
        assert_eq!(webui.dir, root.join("@acme/webui"));
        assert_eq!(webui.exec, root.join("@acme/webui/bin/webui"));
        assert_eq!(
            webui.settings,
            serde_json::json!({
                // Unwritten, so its default.
                "port": 8770,
                "refresh": 60000,
                "allow": ["10.0.0.1", "::1"],
                "limits": {"burst": 20, "rate": 5},
                "title": "監視サービス — afkd",
                "theme": "Light",
                "verbose": true,
            }),
        );

        // With no file at all: the defaults, and a key with none is left out.
        let fileless = Config {
            companions: vec![plugin_config("@acme/webui", &[])],
            ..Config::default()
        };
        assert_eq!(
            companion_specs(&providers, &fileless)[0].settings,
            serde_json::json!({"port": 8770, "refresh": 30000, "theme": "Dark"}),
        );

        // `refresh 1m` and `refresh 60s` both reach here as 60 000 ms (lowered by value), so
        // only a changed value is a different spec — the reload's whole diff.
        let changed = Config {
            companions: vec![plugin_config("@acme/bare", &[]), written(90_000)],
            ..Config::default()
        };
        assert_eq!(
            companion_specs(&providers, &config),
            specs,
            "the fold is a pure function of the config"
        );
        assert_ne!(companion_specs(&providers, &changed), specs);
    }

    /// A companion placed flat, `plugins/webui/`, is `@local/webui` to a config, which names
    /// it through `lang_installed`. The fold resolves it by that install name, so it starts
    /// rather than being silently skipped — and only the companion does, among three shapes.
    #[test]
    fn a_flat_directory_companion_starts_under_its_local_name() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry_with_three_shapes(tmp.path());
        let config = Config {
            companions: vec![
                plugin_config("@local/webui", &[]),
                // Neither is a companion, so neither is run, whatever names it.
                plugin_config("@local/kanban", &[]),
                plugin_config("@local/notes", &[]),
            ],
            ..Config::default()
        };
        let specs = companion_specs(&providers, &config);
        let [spec] = specs.as_slice() else {
            panic!("one companion: {specs:?}");
        };
        assert_eq!(spec.name, "@local/webui");
        assert_eq!(spec.dir, tmp.path().join("webui"));
        assert_eq!(spec.exec, tmp.path().join("webui/webui"));
        assert_eq!(spec.proto, afkd_plugin_host::plugins::PROTO_V2);
        assert_eq!(spec.settings, serde_json::json!({}));
    }

    /// Installs, under `root`, `@acme/kanban`, a provider whose `[config]` sets a required
    /// `token`, a `refresh` and a `retries` with defaults and a `proxy` with none, and
    /// `@acme/webui`, a companion whose `port` defaults to 8770.
    fn plant_kanban_and_webui(root: &std::path::Path) -> ProviderRegistry {
        let plant = |dir: &str, body: &str| {
            std::fs::create_dir_all(root.join(dir)).expect("plugin dir");
            std::fs::write(root.join(dir).join("afkd-plugin.toml"), body).expect("manifest");
        };
        plant(
            "@acme/kanban",
            &format!(
                "{}\n[config]\n\n[[config.setting]]\nname = \"token\"\ntype = \"str\"\n\
                 required = true\n\n[[config.setting]]\nname = \"refresh\"\n\
                 type = \"duration\"\ndefault = \"30s\"\n\n[[config.setting]]\n\
                 name = \"retries\"\ntype = \"int\"\ndefault = 3\n\n[[config.setting]]\n\
                 name = \"proxy\"\ntype = \"str\"\n",
                afkd_plugin_host::testutil::manifest_v2::kanban_fixture("@acme/kanban")
            ),
        );
        plant(
            "@acme/webui",
            "name = \"@acme/webui\"\nversion = \"0.2.0\"\nproto = 2\nshape = \"companion\"\n\
             source = \"/srv/webui\"\nexec = \"bin/webui\"\n\
             [[config.setting]]\nname = \"port\"\ntype = \"int\"\ndefault = 8770\n",
        );
        let (plugins, faults) = Plugins::load_from(root);
        assert!(faults.is_empty(), "{faults:?}");
        ProviderRegistry::with_plugins(plugins)
    }

    /// A provider's settings file is typed as a companion's is: a written duration in
    /// milliseconds, a schema default for an unwritten key, a key with neither left out.
    /// Only a provider gets an entry, so a companion or an install the registry does not
    /// hold is skipped whatever names it.
    #[test]
    fn provider_settings_types_each_providers_file_and_skips_every_other_install() {
        use afkd_lang::Value;
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = plant_kanban_and_webui(tmp.path());

        let text = |t: &str| Value::Str(t.into());
        let config = Config {
            provider_configs: vec![
                plugin_config(
                    "@acme/kanban",
                    &[
                        (
                            "token",
                            SettingValue::Value(text("tok-1 — トークン \"q\"\nsecond line")),
                        ),
                        ("refresh", SettingValue::Value(Value::Duration(60_000))),
                    ],
                ),
                // Not a provider, and not installed: neither is anyone's per-call settings.
                plugin_config(
                    "@acme/webui",
                    &[("port", SettingValue::Value(Value::Int(1)))],
                ),
                plugin_config("@acme/ghost", &[]),
            ],
            ..Config::default()
        };
        assert_eq!(
            provider_settings(&providers, &config),
            BTreeMap::from([(
                "@acme/kanban".to_owned(),
                serde_json::json!({
                    "token": "tok-1 — トークン \"q\"\nsecond line",
                    "refresh": 60_000,
                    // Unwritten, so its default; `proxy` has none and is left out.
                    "retries": 3,
                }),
            )])
        );
    }

    /// Two configurations on one daemon that set one provider and one companion, each with
    /// values of its own, keep a settings entry and a companion each, named under their
    /// configuration and typed by the one installed plugin's schema.
    #[test]
    fn two_configurations_setting_one_plugin_get_an_entry_each() {
        use afkd_lang::Value;
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = plant_kanban_and_webui(tmp.path());
        let configuration = |name: &str, token: &str, port: i64| {
            Config {
                provider_configs: vec![plugin_config(
                    "@acme/kanban",
                    &[("token", SettingValue::Value(Value::Str(token.into())))],
                )],
                companions: vec![plugin_config(
                    "@acme/webui",
                    &[("port", SettingValue::Value(Value::Int(port)))],
                )],
                ..Config::default()
            }
            .under(name, tmp.path())
        };
        let config = crate::configurations::merged([
            configuration("develop", "develop — 開発 \"q\"\nline 2", 8771),
            configuration("ops", "ops — 運用", 8772),
        ]);

        let typed =
            |token: &str| serde_json::json!({"token": token, "refresh": 30_000, "retries": 3});
        assert_eq!(
            provider_settings(&providers, &config),
            BTreeMap::from([
                (
                    "develop/@acme/kanban".to_owned(),
                    typed("develop — 開発 \"q\"\nline 2")
                ),
                ("ops/@acme/kanban".to_owned(), typed("ops — 運用")),
            ])
        );
        let webui = tmp.path().join("@acme/webui");
        let spec = |name: &str, port: i64| CompanionSpec {
            name: name.to_owned(),
            exec: webui.join("bin/webui"),
            dir: webui.clone(),
            proto: afkd_plugin_host::plugins::PROTO_V2,
            settings: serde_json::json!({ "port": port }),
            // A plain load names no state root.
            state_dir: None,
        };
        assert_eq!(
            companion_specs(&providers, &config),
            [
                spec("develop/@acme/webui", 8771),
                spec("ops/@acme/webui", 8772)
            ]
        );
    }

    /// A plugin `provider` whose `linear` trigger kind declares a board tracker's typed
    /// settings — three required strings, a `list` filter and a duration.
    fn plant_lifecycle_provider(root: &std::path::Path) -> ProviderRegistry {
        let home = root.join("linear");
        std::fs::create_dir_all(&home).expect("plugin dir");
        let setting = |name: &str, ty: &str| format!("[[kind.setting]]\nname = \"{name}\"\n{ty}\n");
        std::fs::write(
            home.join("afkd-plugin.toml"),
            [
                "name = \"linear\"\nversion = \"0.3.1\"\nproto = 2\nshape = \"provider\"\n\
                 source = \"/srv/linear\"\nexec = \"afkd-linear\"\n\
                 \n[[kind]]\nname = \"linear\"\nrole = \"trigger\"\nmain = true\n",
                &setting("board", "type = \"str\"\nrequired = true"),
                &setting("api_key", "type = \"str\"\nrequired = true"),
                &setting("token", "type = \"str\"\nrequired = true"),
                &setting("every", "type = \"duration\""),
                &setting("without_label", "type = \"list[str]\""),
                "[[kind.slot]]\nname = \"on_run\"\n\
                 param = [ { name = \"run\", type = \"afkd.Run\" } ]\n",
            ]
            .concat(),
        )
        .expect("manifest");
        let (plugins, faults) = Plugins::load_from(root);
        assert!(faults.is_empty(), "{faults:?}");
        ProviderRegistry::with_plugins(plugins)
    }

    #[test]
    fn build_worker_router_rejects_an_unknown_worker_kind() {
        // An agent whose `worker_kind` no provider registered is a configuration error,
        // caught at wiring (before any run), carrying the role, the offending kind, and
        // the agent's source line for the diagnostic.
        let providers = ProviderRegistry::builtin();
        let groups = ChildProcessGroups::new();
        // The Ok arm is not `Debug` (a boxed `dyn Worker`), so match rather than `expect_err`.
        let imports = ProviderSettings::new(BTreeMap::new());
        match build_worker_router(&providers, &[agent("a", "nope", 7)], &groups, &imports) {
            Err(ConfigError::UnknownKind {
                role, kind, line, ..
            }) => {
                assert_eq!(role, "worker");
                assert_eq!(kind, "nope");
                assert_eq!(line, 7);
            }
            Err(other) => panic!("expected UnknownKind, got {other:?}"),
            Ok(_) => panic!("an unknown worker kind must be refused"),
        }
    }

    #[test]
    fn build_worker_router_runs_a_v2_plugin_agent_with_typed_settings() {
        // A proto 2 worker kind is routed by `<install>.<kind>`, as the lowered agent names
        // it, and its agent's settings reach the plugin typed as the manifest declares them
        // (the companion test holds the whole type table): a wide-glyph string as itself, an
        // unwritten duration its default in milliseconds, an unwritten key with none left
        // out. The manifest's own `timeout` and `session` are shadowed by afkd's common agent
        // keys, so neither crosses — not even the `session` the agent wrote, which is afkd's.
        use afkd_lang::Value;
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("@acme/echoer");
        std::fs::create_dir_all(&dir).expect("plugin dir");
        let setting = |name: &str, ty: &str| format!("[[kind.setting]]\nname = \"{name}\"\n{ty}\n");
        std::fs::write(
            dir.join("afkd-plugin.toml"),
            [
                "name = \"@acme/echoer\"\nversion = \"0.1.0\"\nproto = 2\nshape = \"provider\"\n\
                 source = \"/srv/echoer\"\nexec = \"bin/echoer\"\n\
                 [[kind]]\nname = \"echoer\"\nrole = \"worker\"\nmain = true\n",
                &setting("model", "type = \"str\""),
                &setting("budget", "type = \"duration\"\ndefault = \"30s\""),
                &setting("note", "type = \"str\""),
                &setting("timeout", "type = \"str\""),
                &setting("session", "type = \"str\""),
                "[[kind.reply]]\nname = \"score\"\ntype = \"int\"\n",
            ]
            .concat(),
        )
        .expect("manifest");
        std::fs::create_dir_all(dir.join("bin")).expect("bin dir");
        let seen = tmp.path().join("request.json");
        let exec = dir.join("bin/echoer");
        std::fs::write(
            &exec,
            format!(
                "#!/bin/sh\nhead -n 1 > '{}'\n\
                 printf '%s\\n' '{{\"outcome\":\"finished\",\"proto\":2,\"fields\":{{\"score\":7}}}}'\n",
                seen.display()
            ),
        )
        .expect("exec");
        std::fs::set_permissions(&exec, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod");
        let (plugins, faults) = Plugins::load_from(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        // A child is handed its plugin's state directory, so the load names a root for them.
        let providers =
            ProviderRegistry::with_plugins(plugins.with_state_root(&tmp.path().join("state")));

        let text = |t: &str| Value::Str(t.into());
        let reviewer = Agent {
            plugin_settings: vec![
                ("model".into(), SettingValue::Value(text("fast — 速い"))),
                ("session".into(), SettingValue::Word("shared".into())),
            ],
            ..agent("reviewer", "@acme/echoer.echoer", 4)
        };
        let groups = ChildProcessGroups::new();
        let imports = ProviderSettings::new(BTreeMap::new());
        let (router, _reqs) = build_worker_router(&providers, &[reviewer], &groups, &imports)
            .unwrap_or_else(|e| panic!("a v2 plugin agent routes: {e:?}"));

        let task = WorkerTask::new("reviewer", "@acme/echoer.echoer", "review", tmp.path());
        assert_eq!(
            router.run(&task).expect("the plugin answers"),
            RunOutcome::Finished {
                turns: None,
                cost: None,
                tokens: None,
                text: String::new(),
                session: None,
                fields: BTreeMap::from([("score".into(), Value::Int(7))]),
            }
        );
        let request: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&seen).expect("captured"))
                .expect("valid JSON");
        assert_eq!(
            request["settings"],
            serde_json::json!({
                "model": "fast — 速い",
                // Unwritten, so its default.
                "budget": 30000,
            })
        );
        assert_eq!(request["task"]["worker_kind"], "echoer");
        // The router answers a failed send's extra fields for the kind it routes.
        assert_eq!(
            router.blank_reply_fields("@acme/echoer.echoer"),
            BTreeMap::from([("score".into(), Value::Int(0))])
        );
        assert!(router.blank_reply_fields("claude").is_empty());
    }

    /// The router answers `runs_in_daemon` as the worker it routes the kind to does: a kind
    /// whose worker says so is in the daemon, one whose worker keeps the default is not, and
    /// a kind it routes nowhere is not.
    #[test]
    fn the_router_forwards_runs_in_daemon_per_kind() {
        struct Answering;
        impl Worker for Answering {
            fn run(&self, _task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
                Ok(RunOutcome::finished())
            }

            fn runs_in_daemon(&self, _worker_kind: &str) -> bool {
                true
            }
        }
        struct Default;
        impl Worker for Default {
            fn run(&self, _task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
                Ok(RunOutcome::finished())
            }
        }
        let workers: HashMap<String, Box<dyn Worker + Send + Sync>> = HashMap::from([
            (
                "@acme/échoer.echoer".to_owned(),
                Box::new(Answering) as Box<dyn Worker + Send + Sync>,
            ),
            ("claude".to_owned(), Box::new(Default)),
        ]);
        let router = WorkerRouter { workers };
        assert!(router.runs_in_daemon("@acme/échoer.echoer"));
        assert!(!router.runs_in_daemon("claude"));
        assert!(!router.runs_in_daemon("@acme/nowhere.kind"));
    }

    /// The router hands a jailed task to the worker its kind names with the record and the
    /// tool server's directory it was given, and a kind it routes nowhere to none.
    #[test]
    fn the_router_forwards_run_jailed_with_its_record_and_tools_dir() {
        type Seen = Arc<Mutex<Vec<(String, PathBuf, Option<PathBuf>)>>>;
        struct Recording(Seen);
        impl Worker for Recording {
            fn run(&self, _task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
                Err(WorkerError::Prepare("run, not run_jailed".to_owned()))
            }

            fn run_jailed(
                &self,
                task: &WorkerTask,
                record: &RunContext,
                tools_dir: Option<&std::path::Path>,
            ) -> Result<RunOutcome, WorkerError> {
                lock(&self.0).push((
                    task.agent_name.clone(),
                    record.scratch_dir.clone(),
                    tools_dir.map(std::path::Path::to_path_buf),
                ));
                Ok(RunOutcome::finished())
            }
        }
        let seen: Seen = Arc::default();
        let workers: HashMap<String, Box<dyn Worker + Send + Sync>> = HashMap::from([(
            "@acme/échoer.echoer".to_owned(),
            Box::new(Recording(Arc::clone(&seen))) as Box<dyn Worker + Send + Sync>,
        )]);
        let router = WorkerRouter { workers };
        let record = RunContext::new("/work", "/scratch/run-1", RunToken::new("run-1"));
        let tools = PathBuf::from("/tmp/afkd-tools-AbC123");

        let task = WorkerTask::new("reviewer", "@acme/échoer.echoer", "review", "/work");
        for dir in [Some(tools.as_path()), None] {
            let outcome = router
                .run_jailed(&task, &record, dir)
                .expect("the routed worker answers");
            assert_eq!(outcome, RunOutcome::finished());
        }
        assert_eq!(
            *lock(&seen),
            [
                (
                    "reviewer".to_owned(),
                    PathBuf::from("/scratch/run-1"),
                    Some(tools)
                ),
                ("reviewer".to_owned(), PathBuf::from("/scratch/run-1"), None),
            ]
        );
        let elsewhere = WorkerTask::new("reviewer", "@acme/nowhere.kind", "review", "/work");
        let outcome = router
            .run_jailed(&elsewhere, &record, None)
            .expect("an unrouted kind answers no reply");
        assert_eq!(outcome, RunOutcome::no_reply());
        assert_eq!(lock(&seen).len(), 2, "the unrouted kind reached no worker");
    }

    #[test]
    fn plugin_imports_are_the_configs_qualified_imports() {
        let config = Config {
            plugin_imports: vec![
                "develop/@acme/kanban".to_owned(),
                "ops/@acme/kanban".to_owned(),
            ],
            ..Config::default()
        };
        assert_eq!(
            plugin_imports(&config),
            BTreeSet::from([
                "develop/@acme/kanban".to_owned(),
                "ops/@acme/kanban".to_owned()
            ])
        );
        assert!(plugin_imports(&Config::default()).is_empty());
    }

    /// A minimal never-emitting [`ServiceCtx`] naming `service` — enough to drive a
    /// trigger factory's construct path without a live sink/report.
    fn ctx(service: &str) -> ServiceCtx {
        ServiceCtx {
            root: PathBuf::from("/work"),
            scratch_root: PathBuf::from("/scratch"),
            service_name: service.to_owned(),
            // No roster: these factories never poll, so nothing reads it.
            service_roster: Arc::from([]),
            sink: afkd_engine::log::stdio_sink(),
            report: afkd_engine::report::ReportHandle::noop(),
            naming_clock: Arc::new(afkd_engine::logclock::EpochLogClock),
            run_log: None,
            trace_sink: None,
            webhook_bind: false,
            queue: None,
            ephemeral_scratch_root: None,
        }
    }

    /// A settings tree whose entries carry whitespace-split flag-lists, for driving a
    /// trigger factory directly (`"1 last"` ⇒ the two-token `day` list).
    fn settings(entries: &[(&str, &str)]) -> SettingsTree {
        use afkd_lang::{SettingsEntry, SettingsValue};
        SettingsTree::from_entries(
            entries
                .iter()
                .enumerate()
                .map(|(i, (k, v))| SettingsEntry {
                    key: (*k).to_owned(),
                    line: 10 + i,
                    value: Some(SettingsValue::List(
                        v.split_whitespace().map(str::to_owned).collect(),
                    )),
                    block: None,
                })
                .collect(),
        )
    }

    #[test]
    fn monthly_trigger_factory_builds_every_day_list() {
        // Every `day` list builds the trigger, as written: a numeric `31` that skips the short
        // months and a `Fifth_<Wd>` that skips the months with four (ADR-0054) as surely as
        // `1`, `Last`, `First_`…`Fourth_` and `Last_<Wd>`, which always occur.
        let groups = ChildProcessGroups::new();
        for days in [
            "31",
            "First_Mon Fifth_Mon Last_Fri",
            "1 Last First_Mon Second_Tue Third_Wed Fourth_Thu Last_Fri",
            "31 Fifth_Sun",
        ] {
            let built = monthly_trigger_factory(
                &settings(&[("day", days), ("at", "09:00")]),
                &ctx("month_end"),
                &groups,
            )
            .unwrap_or_else(|e| panic!("day {days} builds: {e:?}"));
            assert!(!built.prepares_scratch, "{days}");
            assert!(!built.manual, "{days}");
        }
    }

    #[test]
    fn ordinal_days_maps_every_ordinal_token() {
        // Each config `OrdinalToken` lowers to its engine `Nth`, over both halves the
        // target takes: a named weekday (through `days_to_weekdays`) and the Mon–Fri
        // class, which carries no weekday at all (ADR-0078).
        let tokens = [
            (OrdinalToken::First, Nth::First),
            (OrdinalToken::Second, Nth::Second),
            (OrdinalToken::Third, Nth::Third),
            (OrdinalToken::Fourth, Nth::Fourth),
            (OrdinalToken::Fifth, Nth::Fifth),
            (OrdinalToken::Last, Nth::Last),
        ];
        for (ordinal, nth) in tokens {
            assert_eq!(
                ordinal_days(&[OrdinalDayToken {
                    ordinal,
                    target: DayTargetToken::Named(4)
                }]),
                vec![OrdinalDay {
                    nth,
                    target: DayTarget::Named(Weekday::Fri)
                }]
            );
            assert_eq!(
                ordinal_days(&[OrdinalDayToken {
                    ordinal,
                    target: DayTargetToken::Business
                }]),
                vec![OrdinalDay {
                    nth,
                    target: DayTarget::Business
                }]
            );
        }
        assert_eq!(ordinal_days(&[]), [] as [OrdinalDay; 0]);
    }

    #[test]
    fn manual_trigger_factory_builds_on_empty() {
        // A `manual` trigger takes no settings: an empty tree builds (no scratch).
        let groups = ChildProcessGroups::new();
        let built = manual_trigger_factory(&settings(&[]), &ctx("deploy"), &groups)
            .expect("empty manual settings build");
        assert!(!built.prepares_scratch);
        // The one `true`: the on-demand `t` naming signal (ADR-0050 §6a).
        assert!(built.manual);
    }

    /// A settings tree whose entries carry **scalar** values (not the `settings` helper's
    /// whitespace lists), for driving the webhook factory whose `id`/`listen` are scalars.
    fn scalar_settings(entries: &[(&str, &str)]) -> SettingsTree {
        use afkd_lang::{SettingsEntry, SettingsValue};
        SettingsTree::from_entries(
            entries
                .iter()
                .enumerate()
                .map(|(i, (k, v))| SettingsEntry {
                    key: (*k).to_owned(),
                    line: 10 + i,
                    value: Some(SettingsValue::Scalar((*v).to_owned())),
                    block: None,
                })
                .collect(),
        )
    }

    #[test]
    fn webhook_trigger_factory_checks_its_id_and_listen() {
        // A short id still builds the trigger (no scratch, not manual), as a 32+-char id
        // does: its length is an `afkd lint` finding, at its span. `webhook_bind:
        // false` (the ctx default) uses the detached source, so no socket is bound. A missing
        // `id` and a malformed `host:port` fault at build, tagged with the `webhook` kind and
        // the key as the config writes it (`secret`, lowered to `id`).
        let groups = ChildProcessGroups::new();
        let strong = "0123456789abcdef0123456789abcdef";
        for (entries, want) in [
            (&[("id", "short-id")][..], Ok(())),
            (&[("id", strong)], Ok(())),
            (&[], Err("secret")),
            (
                &[("id", strong), ("listen", "not-an-address")],
                Err("listen"),
            ),
        ] {
            match (
                webhook_trigger_factory(&scalar_settings(entries), &ctx("deploy"), &groups),
                want,
            ) {
                (Ok(built), Ok(())) => {
                    assert!(!built.prepares_scratch, "{entries:?}");
                    assert!(!built.manual, "{entries:?}");
                }
                (Err(ConfigError::InvalidSetting { kind, key, .. }), Err(want)) => {
                    assert_eq!(kind, WEBHOOK_KIND, "{entries:?}");
                    assert_eq!(key, want, "{entries:?}");
                }
                (Err(other), want) => panic!("{entries:?}: {other:?}, wanted {want:?}"),
                (Ok(_), Err(want)) => panic!("{entries:?}: built, wanted a refusal of {want}"),
            }
        }
    }

    /// A test-local counting [`StepsRunner`] that also **announces** each run on an
    /// `mpsc::Sender`, so a watch regression blocks on the run itself instead of polling
    /// a counter behind a sleep. That rendezvous is why it is not
    /// `engine::testutil::ScriptRunner`: the shared runner is deliberately passive (it
    /// records and returns, and signals nothing), and bending it to carry one site's
    /// channel would put a timing seam into every consumer.
    struct CountingSteps {
        runs: std::sync::atomic::AtomicUsize,
        ran: std::sync::mpsc::Sender<()>,
    }

    impl CountingSteps {
        /// Counts runs and announces each one on the returned receiver, so a watch test can
        /// block on the run itself instead of polling a counter behind a sleep.
        fn new() -> (Self, std::sync::mpsc::Receiver<()>) {
            let (ran, rx) = std::sync::mpsc::channel();
            (
                Self {
                    runs: std::sync::atomic::AtomicUsize::new(0),
                    ran,
                },
                rx,
            )
        }

        fn runs(&self) -> usize {
            self.runs.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl afkd_engine::step::StepsRunner for CountingSteps {
        fn run_once(&self, _base: &RunContext) -> afkd_engine::signal::Signal {
            self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = self.ran.send(());
            afkd_engine::signal::Signal::Proceed
        }

        fn run_body(&self, _base: &RunContext, _body: &Body) -> afkd_engine::signal::Signal {
            afkd_engine::signal::Signal::Proceed
        }
    }

    #[test]
    fn a_queued_plugin_factory_hands_the_lane_to_the_trigger() {
        // The plumb is one line in the claim-bearing factory and a forgotten one degrades
        // silently (back to claiming a unit it then waits minutes to start), so it gets a
        // wired test rather than a reading. With the lane held, the built trigger's beat
        // must park BEFORE it spawns its plugin — the narrated wait line and the reported
        // `queued` state are the proof the slot really reached it. The plugin's executable
        // is never written, so a beat that skipped the lane would fault on the missing
        // binary instead of waiting.
        use afkd_engine::queue::QueueSlot;
        use afkd_engine::sync::StopToken;
        use afkd_engine::testutil::{
            FakeClock, RecordingReporter, RecordingSink, ScriptRunner, Tick,
        };
        use afkd_lang::{SettingsEntry, SettingsValue};

        let slot = QueueSlot::new("ops.heavy");
        let capture = RecordingSink::shared();
        // A recording handle rather than the noop: the slot alone proves half the plumb,
        // and a factory that wired the lane but dropped `ctx.report` would leave the wait
        // as unannounced as no edge at all.
        let recorder = RecordingReporter::shared();
        let ctx = ServiceCtx {
            root: PathBuf::from("/work"),
            scratch_root: PathBuf::from("/scratch"),
            service_name: "triage".to_owned(),
            // No roster: these factories never poll, so nothing reads it.
            service_roster: Arc::from([]),
            sink: Arc::clone(&capture) as Arc<dyn afkd_engine::log::LogSink>,
            report: recorder.handle("triage"),
            naming_clock: Arc::new(afkd_engine::logclock::EpochLogClock),
            run_log: None,
            trace_sink: None,
            webhook_bind: false,
            // The default level: this factory test's subject is the wiring of the lane
            // into the beat, not the order the lane grants in.
            queue: Some(afkd_engine::queue::Lane::from(Arc::clone(&slot))),
            ephemeral_scratch_root: None,
        };
        let scalars = |entries: &[(&str, &str)]| {
            SettingsTree::from_entries(
                entries
                    .iter()
                    .enumerate()
                    .map(|(i, (k, v))| SettingsEntry {
                        key: (*k).to_owned(),
                        line: 10 + i,
                        value: Some(SettingsValue::Scalar((*v).to_owned())),
                        block: None,
                    })
                    .collect(),
            )
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = plant_lifecycle_provider(tmp.path());
        let groups = ChildProcessGroups::new();
        let built = plugin_trigger_factory(
            providers
                .plugins
                .trigger("@local/linear.linear")
                .expect("the kind"),
            &scalars(&[
                ("board", "https://example.invalid/b/abc/ship"),
                ("api_key", "k"),
                ("token", "t"),
            ]),
            &[],
            &ctx,
            &groups,
        )
        .expect("the plugin trigger builds");

        let held = slot.hold();
        let stop = StopToken::new();
        let driver = {
            let trigger = Arc::clone(&built.trigger);
            let stop = stop.clone();
            std::thread::spawn(move || {
                trigger.drive(
                    &ScriptRunner::proceeding(),
                    &FakeClock::interrupting([Tick::Elapsed]),
                    &stop,
                );
            })
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !capture.saw("waiting for queue ops.heavy") {
            assert!(
                std::time::Instant::now() < deadline,
                "the factory never handed the lane to the trigger: {:?}",
                capture.texts()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        // The state half of the same park, on the lane the resolver stamped.
        assert_eq!(
            recorder.snapshot(),
            vec!["queued_to_poll:triage:ops.heavy".to_owned()],
            "the reporter did not reach the built trigger"
        );
        // Cut the wait rather than granting it: the beat ends having polled nothing — and
        // a stop-cut wait gets no close, so the vector above is also the final one.
        stop.stop();
        driver.join().unwrap();
        drop(held);
        assert_eq!(
            recorder.snapshot(),
            vec!["queued_to_poll:triage:ops.heavy".to_owned()],
            "a stop-cut wait announced a close"
        );
    }

    /// A hermetic `ServiceCtx` for the `fswatch` factory tests, with the DEFAULT root
    /// `.` (what omitting `work_dir` yields), so an absolute `paths` entry is what
    /// resolves each watched root.
    fn watch_ctx(service_name: &str) -> ServiceCtx {
        ServiceCtx {
            root: PathBuf::from("."),
            scratch_root: PathBuf::from("/scratch"),
            service_name: service_name.to_owned(),
            // No roster: these factories never poll, so nothing reads it.
            service_roster: Arc::from([]),
            sink: afkd_engine::log::stdio_sink(),
            report: afkd_engine::report::ReportHandle::noop(),
            naming_clock: Arc::new(afkd_engine::logclock::EpochLogClock),
            run_log: None,
            trace_sink: None,
            webhook_bind: false,
            queue: None,
            ephemeral_scratch_root: None,
        }
    }

    /// The `fswatch` settings for a factory test: the `paths` list, an optional `glob`,
    /// and a short `debounce` so the poll below stays tight. Scalar/list values (not the
    /// `settings` helper's whitespace lists) so `debounce` reads as a duration.
    fn watch_settings(paths: &[&std::path::Path], glob: Option<&str>) -> SettingsTree {
        use afkd_lang::{SettingsEntry, SettingsValue};
        let mut entries = vec![
            SettingsEntry {
                key: "paths".to_owned(),
                line: 10,
                value: Some(SettingsValue::List(
                    paths
                        .iter()
                        .map(|p| p.to_str().unwrap().to_owned())
                        .collect(),
                )),
                block: None,
            },
            SettingsEntry {
                key: "debounce".to_owned(),
                line: 12,
                value: Some(SettingsValue::Scalar("50ms".to_owned())),
                block: None,
            },
        ];
        if let Some(glob) = glob {
            entries.push(SettingsEntry {
                key: "glob".to_owned(),
                line: 11,
                value: Some(SettingsValue::Scalar(glob.to_owned())),
                block: None,
            });
        }
        SettingsTree::from_entries(entries)
    }

    /// Drives `trigger` on its own thread against a fresh counting runner, and returns the
    /// runner, the per-run signal, the driver handle and its stop — the shape every
    /// watch factory test below shares.
    fn drive_watch(
        trigger: &Arc<dyn Trigger + Send + Sync>,
    ) -> (
        Arc<CountingSteps>,
        std::sync::mpsc::Receiver<()>,
        std::thread::JoinHandle<()>,
        StopToken,
    ) {
        let (counting, ran) = CountingSteps::new();
        let runner = Arc::new(counting);
        let stop = StopToken::new();
        let driver = {
            let trigger = Arc::clone(trigger);
            let runner = Arc::clone(&runner);
            let stop = stop.clone();
            std::thread::spawn(move || {
                trigger.drive(runner.as_ref(), &SystemClock, &stop);
            })
        };
        (runner, ran, driver, stop)
    }

    #[test]
    fn watch_runs_on_a_paths_entry_that_names_a_file() {
        // The flagship example config's own pair, end to end: `paths "docs" "README.md"`
        // with `glob "**/*.md"`. The README half ran ZERO times before — an event on
        // the file root stripped to the empty string, which matches no glob — while the
        // `docs` half worked, so the config looked fine. Real `LazyFsWatch`, real
        // `WatchTrigger`, real inotify.
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir(&docs).unwrap();
        std::fs::write(docs.join("guide.md"), "# guide\n").unwrap();
        let readme = dir.path().join("README.md");
        std::fs::write(&readme, "# Läs mig 😀\n").unwrap();

        let built = fswatch_trigger_factory(
            &watch_settings(&[&docs, &readme], Some("**/*.md")),
            &watch_ctx("rebuild_docs"),
            &ChildProcessGroups::new(),
        )
        .expect("the watch trigger builds");
        let (runner, ran, driver, stop) = drive_watch(&built.trigger);

        // Re-issue the edit until it lands: the watcher arms lazily, so an edit lost to
        // a not-yet-armed watcher is replaced rather than waited out.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            std::fs::write(&readme, "# Läs mig 😀 — ändrad\n").unwrap();
            if ran.recv_timeout(Duration::from_millis(200)).is_ok() {
                break;
            }
        }
        stop.stop();
        driver.join().unwrap();
        assert!(
            runner.runs() >= 1,
            "a `paths` entry naming a file must match a `glob` on that file's own name"
        );
    }

    #[test]
    fn an_ignored_writer_does_not_hold_back_a_watch_run() {
        // A `**/*.md` watch with a steady writer under `target/` (a build log every 10 ms):
        // an ignored write leaves the open 50 ms window's deadline alone, so the pending `.md`
        // run lands while the writer runs. Real `LazyFsWatch`, real inotify, real clock.
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("a.md");
        std::fs::write(&notes, "# Notizen\n").unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();

        let built = fswatch_trigger_factory(
            &watch_settings(&[dir.path()], Some("**/*.md")),
            &watch_ctx("render_notes"),
            &ChildProcessGroups::new(),
        )
        .expect("the watch trigger builds");
        let (runner, ran, driver, stop) = drive_watch(&built.trigger);

        // Prime: the watcher arms lazily, so re-issue the edit until a run lands, then let
        // the tree settle so the probe starts from an idle watch.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            std::fs::write(&notes, "# Notizen — 1\n").unwrap();
            if ran.recv_timeout(Duration::from_millis(200)).is_ok() {
                break;
            }
        }
        while ran.recv_timeout(Duration::from_millis(300)).is_ok() {}
        let primed = runner.runs();

        let writing = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let started = std::time::Instant::now();
        std::fs::write(&notes, "# Notizen — 2\n").unwrap();
        let writer = {
            let writing = Arc::clone(&writing);
            let log = target.join("x.log");
            std::thread::spawn(move || {
                let mut line = 0;
                while writing.load(std::sync::atomic::Ordering::SeqCst)
                    && started.elapsed() < Duration::from_secs(3)
                {
                    line += 1;
                    std::fs::write(&log, format!("Compiling crate {line}\n")).unwrap();
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        // The 50 ms debounce plus a margin for a loaded host.
        let landed = ran.recv_timeout(Duration::from_millis(500));
        let waited = started.elapsed();
        writing.store(false, std::sync::atomic::Ordering::SeqCst);
        writer.join().unwrap();
        stop.stop();
        driver.join().unwrap();
        assert!(
            landed.is_ok() && runner.runs() > primed,
            "the `.md` run must land within the debounce while `target/` is written, \
             none after {waited:?}"
        );
    }
}
