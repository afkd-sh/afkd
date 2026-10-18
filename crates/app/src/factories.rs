//! The vendor-aware factory wiring (ADR-0006 §6): the `kind → provider` registry,
//! the vendor-blind worker router, and the per-vendor factory functions that
//! validate a service's settings and construct its worker/trigger.
//!
//! This is the one place in the system that names Claude and Codex; `config` and
//! `engine` never learn a vendor exists, and an issue tracker arrives as an installed
//! plugin rather than a factory here (ADR-0082's 2026-09-26 amendment). The crate root
//! reaches this concern through a small `pub(crate)` seam — [`ProviderRegistry`]
//! (built once and looked up per service), the factory I/O types [`ServiceCtx`] /
//! [`BuiltTrigger`], the [`TriggerFactory`] alias the registry hands back, and
//! [`build_worker_router`] — while the router, the factory functions, and the two
//! lowering helpers stay private to the module. The `*_KIND` trigger vocabulary is
//! owned at the crate root (shared with the `headless` run backend) and imported here.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use afkd_config::{
    daily_config, fswatch_config, hourly_config, instance_base, interval_config, manual_config,
    monthly_config, webhook_config, Agent, Config, ConfigError, ConfigWarning, DayTargetToken,
    EventKindToken, Finding, Guard, OrdinalDayToken, OrdinalToken, SettingsError, SettingsSchema,
    SettingsTree, Step, TriggerHook,
};
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::fswatch::EventKind;
use afkd_engine::readiness::HostRequirement;
use afkd_engine::schedule::{
    DailySchedule, DayTarget, HourlySchedule, MonthlySchedule, Nth, OrdinalDay,
};
use afkd_engine::sync::StopToken;
use afkd_engine::trigger::{
    DailyTrigger, HourlyTrigger, IntervalTrigger, ManualTrigger, MonthlyTrigger, Trigger,
};
use afkd_engine::wallclock::Weekday;
use afkd_engine::watch::{WatchFilter, WatchTrigger};
use afkd_engine::webhook::WebhookTrigger;
use afkd_engine::webhooksource::{DeliveryOutcome, WebhookSource};
use afkd_engine::worker::{RunOutcome, Worker, WorkerError, WorkerTask};
use afkd_forge::drive::{DisposeRunDir, UnitTrigger};
use afkd_system::{ChildProcessGroups, LazyFsWatch, SystemClock, SystemWallClock, WebhookRegistry};

use crate::companion::CompanionSpec;
use crate::pluginaction;
use crate::plugins::{self, ActionProvider, Builtins, InstalledPlugin, PluginKind, Plugins, Shape};
use crate::plugintrigger::{PluginSpine, PluginTrigger, PluginUnits};
use crate::pluginworker::{self, PluginWorker};
use crate::{
    DAILY_KIND, FSWATCH_KIND, HOURLY_KIND, INTERVAL_KIND, MANUAL_KIND, MONTHLY_KIND, WEBHOOK_KIND,
};

/// Builds a worker provider for the agents of one `worker_kind`: validates each
/// agent's settings and returns the boxed [`Worker`] **paired with the host
/// requirements it declares** (a bad setting ⇒ `ConfigError`).
///
/// A provider with no host need (one that does not implement the trait) yields an
/// empty list.
///
/// The third tuple element is the non-fatal [`ConfigWarning`]s the settings raised
/// (today an unrecognized `model`): the value still constructs, but the caller bubbles
/// the nudge up to the surface that presents it. A provider that raises none returns an
/// empty list.
type WorkerFactory = fn(&[&Agent], &Arc<ChildProcessGroups>) -> Result<BuiltWorker, ConfigError>;

/// One worker factory's output: the boxed [`Worker`], the host requirements it declares
/// (ADR-0014 §7), and the non-fatal [`ConfigWarning`]s its settings raised.
type BuiltWorker = (
    Box<dyn Worker + Send + Sync>,
    Vec<HostRequirement>,
    Vec<ConfigWarning>,
);

/// The assembled worker router: the shared `dyn Worker`, the de-duplicated config-wide
/// host requirements, and the accumulated non-fatal worker-build [`ConfigWarning`]s.
type BuiltRouter = (
    Arc<dyn Worker + Send + Sync>,
    Vec<HostRequirement>,
    Vec<ConfigWarning>,
);

/// Builds a trigger provider from a trigger's settings and its service context:
/// validates the settings and returns a [`BuiltTrigger`] (a bad setting ⇒
/// `ConfigError`).
pub(crate) type TriggerFactory =
    fn(&SettingsTree, &ServiceCtx, &Arc<ChildProcessGroups>) -> Result<BuiltTrigger, ConfigError>;

pub(crate) struct BuiltTrigger {
    // `Arc<dyn Trigger + Send + Sync>` (not `Box`) so the supervisor can retain the
    // recipe and re-arm the service on a fresh thread after a control Stop/Start
    // (ADR-0026): the trigger is shared across re-arms.
    pub(crate) trigger: Arc<dyn Trigger + Send + Sync>,
    pub(crate) prepares_scratch: bool,
    /// Whether this is the `manual` (operator-`t`-only) trigger (ADR-0050 §6a): the pure
    /// naming-layer signal the wiring hands the keyless [`ScratchPolicy::PerRunSubdir`] so
    /// an on-demand run's run id carries `-m` in the attempt slot. Only
    /// [`manual_trigger_factory`] sets `true`; every scheduled/vendor trigger leaves it
    /// `false`. The claim/dedup path is untouched.
    pub(crate) manual: bool,
    /// Whether this trigger **claims a unit** and so exports a `@{run:thread}` onto the
    /// per-run context (ADR-0067): `true` for a plugin trigger, which claims a unit through
    /// the spine, `false` for the seven compiled-in keyless ones
    /// (interval/daily/hourly/monthly/fswatch/webhook/manual). Set explicitly at each site
    /// — semantically distinct from `prepares_scratch`, not aliased to it. Consumed by the
    /// load-time keyless-gate check in `collect_wiring_errors`: a `@{run:thread}` in an
    /// agent reachable from a `provides_claim == false` service is a hard config fault.
    pub(crate) provides_claim: bool,
    /// The non-fatal [`ConfigWarning`]s this trigger's settings raised (today a
    /// `monthly` day-of-month overshoot, ADR-0048, or its ordinal-weekday sibling,
    /// ADR-0054), with an **empty** `file` — stamped with the root config path at the
    /// `collect_wiring_errors` seam, exactly as the worker warnings are. Empty for every
    /// trigger that raises none.
    pub(crate) warnings: Vec<ConfigWarning>,
}

/// The per-service context a trigger factory needs (the working location and the
/// scratch root the per-run/per-attempt subdir is created beneath), plus the
/// service's log sink (ADR-0027) so a trigger's own drive-path diagnostics route
/// through the same capturing sink the runner and supervisor use — teed into the run's
/// `run.log` and broadcast to attached `afkd top` clients (ADR-0063) like every other
/// line, never dropped on raw stderr. Under the default
/// [`StdioSink`](afkd_engine::log::StdioSink) (headless `run`) those diagnostics still
/// reach the console, timestamp-prefixed by the wrapping `StampingSink` (only the inner
/// `StdioSink`'s own bytes are unchanged).
pub(crate) struct ServiceCtx {
    pub(crate) root: PathBuf,
    pub(crate) scratch_root: PathBuf,
    /// The service's name — carried so a trigger factory can attribute a settings
    /// warning to it (the `monthly` overshoot names its service, ADR-0048).
    pub(crate) service_name: String,
    /// Every service this daemon runs, instance suffixes stripped and de-duplicated
    /// ([`crate::service_roster`]). Carried for the claim-bearing trigger factory, whose
    /// plugin has to tell a sibling service from one this config no longer runs — a plugin
    /// trigger's `hello` hands it over. Empty on a build that never polls. Shared: one
    /// allocation per build, not one per service.
    pub(crate) service_roster: Arc<[String]>,
    /// The service's log sink, shared with the runner + supervisor fault path.
    pub(crate) sink: Arc<dyn afkd_engine::log::LogSink>,
    /// The service's report handle (ADR-0024): the observer-bound handle on a supervised
    /// (headless) run, so a trigger's own non-run diagnostics reach the status file and
    /// every attached `afkd top` client; the no-op handle on the hermetic
    /// `validate`/`doctor` build, which binds no reporter.
    pub(crate) report: afkd_engine::report::ReportHandle,
    /// The civil-time clock a vendor `CallerPrepared` trigger mints its per-run dir
    /// names against (ADR-0050 §5): the same shared [`SystemLogClock`] the sink stamps
    /// with, so a run's dir name and its log stamps read one instant. The vendor
    /// triggers take the engine's `Arc<dyn LogClock>` (staying hermetic — they name no
    /// tz library).
    pub(crate) naming_clock: Arc<dyn afkd_engine::logclock::LogClock>,
    /// The per-run file-log tee (ADR-0050 §4) a vendor `CallerPrepared` trigger installs
    /// each run's `run.log` into. `Some` on the run path, `None` on the
    /// `validate`/`doctor` build (which never runs).
    pub(crate) run_log: Option<Arc<afkd_engine::log::RunFileTee>>,
    /// The per-run trace sink (ADR-0068) a vendor `CallerPrepared` trigger arms each run's
    /// `trace.jsonl` on, beside its `run.log`. The **same** `Arc<JsonlTraceSink>` the
    /// service's `TraceHandle` fans events to, so whichever seam runs arms/clears one sink.
    /// `Some` on the run path, `None` on the `validate`/`doctor` build (which never runs).
    pub(crate) trace_sink: Option<Arc<afkd_engine::log::JsonlTraceSink>>,
    /// Whether a `webhook` trigger (ADR-0055) should register against the shared inbound
    /// server and thus arm a real bound socket. `true` on the run path; `false` on the
    /// hermetic `validate`/`doctor` build, which constructs the trigger only to read its
    /// warnings and must never bind a socket (a detached source is used instead).
    pub(crate) webhook_bind: bool,
    /// The `queue NAME { priority … }` lane this service joined (ADR-0009), `None` when
    /// it named none. Read only by the seven **claim-bearing** trigger factories —
    /// exactly as `webhook_bind` is read only by one — because a forge beat claims a unit
    /// remotely before it reaches the runner and so has to hold the lane from above the
    /// poll. That is also why the level has to reach here and not only the
    /// `QueuedRunner`: for a poller, the pre-poll acquire is the one that decides its
    /// place in the line. The keyless triggers keep gating through the `QueuedRunner`
    /// alone. `None` on the hermetic `validate`/`doctor` build, like `run_log`/
    /// `trace_sink`.
    pub(crate) queue: Option<afkd_engine::queue::Lane>,
    /// `Some(<temp>/afkd/runs/<service>)` only for a `persist_runs false` service: the
    /// temp base a plugin trigger mints each attempt's live scratch under, before
    /// [`unit_ephemeral_scratch`] disposes of it. Read only by the plugin trigger
    /// factory; the keyless path gets the same value through
    /// `ServiceRunner::with_ephemeral_scratch_root`. `None` for `persist_runs true`.
    pub(crate) ephemeral_scratch_root: Option<PathBuf>,
}

/// A plugin trigger's `persist_runs false` wiring for the temp base `root`: the base plus
/// [`afkd_system::fs::dispose_run_dir`], the same disposal the keyless `ServiceRunner`
/// reaps through, so the two paths cannot drift. `None` stays `None` (keep every run).
pub(crate) fn unit_ephemeral_scratch(root: Option<PathBuf>) -> Option<(PathBuf, DisposeRunDir)> {
    root.map(|temp| {
        (
            temp,
            Arc::new(afkd_system::fs::dispose_run_dir) as DisposeRunDir,
        )
    })
}

/// The claim-journal binding for `ctx`'s service (ADR-0059), or `None` off the
/// headless run path (where no journal is installed). The forge trigger factories hand
/// this to each trigger so it records/releases/reaps its claimed units.
fn claim_tracker(ctx: &ServiceCtx) -> Option<afkd_engine::claimjournal::ClaimTracker> {
    crate::claims::current_claim_journal().map(|journal| {
        afkd_engine::claimjournal::ClaimTracker::new(journal, ctx.service_name.clone())
    })
}

/// The due-journal binding for `ctx`'s service (`catch_up`), or `None` when the service
/// did not ask for it or no journal is installed (the hermetic `validate`/`doctor` build).
/// The four time-trigger factories hand this to their trigger so its next-due instant
/// survives a restart. `instances` copies carry distinct names, so each keeps its own
/// record.
fn due_tracker(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    kind: &'static str,
) -> Result<Option<afkd_engine::duejournal::DueTracker>, ConfigError> {
    if !settings
        .bool("catch_up")
        .map_err(|e| invalid_setting(kind, e))?
    {
        return Ok(None);
    }
    Ok(crate::current_due_journal()
        .map(|journal| afkd_engine::duejournal::DueTracker::new(journal, ctx.service_name.clone())))
}

/// How a kind is provided: by a compiled-in factory, or by an installed plugin's manifest
/// (ADR-0082). One enum per role, because the two carry different factory types.
///
/// The built-in arm always wins the lookup — discovery already refuses a manifest that
/// names a built-in kind, so the precedence here is belt-and-braces: a config that means
/// `trigger interval` can never silently get someone else's.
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

/// The `kind → provider` map. The only vendor-aware place in the system;
/// `config` and `engine` never learn a vendor exists.
///
/// It carries **two** tiers since ADR-0082: the compiled-in factories, and whatever is
/// installed under `<config dir>/plugins`. The plugin tier is an owned [`Plugins`] value
/// — a registry is *carried* by a build rather than rediscovered, so no build function
/// ever reads the filesystem and the live `autoscale` mint path does no directory walk.
/// [`Self::builtin`] carries the empty tier, so every test that takes it is plugin-free by
/// construction and can never be steered by the developer's own config directory.
pub struct ProviderRegistry {
    workers: HashMap<&'static str, WorkerFactory>,
    triggers: HashMap<&'static str, TriggerFactory>,
    plugins: Plugins,
}

impl ProviderRegistry {
    /// The compiled-in registry: the seven vendor-blind triggers and the two workers, and
    /// **no** plugins. A tracker is not added here: it is a plugin an operator installs.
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

    /// The compiled-in registry plus an already-loaded plugin tier — the constructor the
    /// two discovery constructors and the plugin tests share.
    pub(crate) fn with_plugins(plugins: Plugins) -> Self {
        Self {
            plugins,
            ..Self::builtin()
        }
    }

    /// Discover what is installed under this host's config directory, **accumulating**
    /// every manifest fault as a located [`Finding`] (ADR-0082 §9).
    ///
    /// The registry it returns holds every plugin that *did* load, so a config naming a
    /// good plugin's kind still validates beside a broken neighbour.
    pub fn installed() -> (Self, Vec<Finding>) {
        let (plugins, faults) = Self::discover_plugins();
        let findings = faults
            .into_iter()
            .map(|error| Finding {
                file: manifest_path_of(&error),
                error,
            })
            .collect();
        (Self::with_plugins(plugins), findings)
    }

    /// [`Self::installed`]'s first-fault twin: the constructor `doctor`, the run path and
    /// the daemon take, so all three refuse a broken manifest identically while
    /// `validate` cards them all.
    ///
    /// Mirrors the config loader's own `load_collecting`/`load` duality, so the "every
    /// fault vs. the first" choice lives at one place rather than at each discovery site.
    pub fn installed_strict() -> Result<Self, ConfigError> {
        let (plugins, faults) = Self::discover_plugins();
        match faults.into_iter().next() {
            Some(fault) => Err(fault),
            None => Ok(Self::with_plugins(plugins)),
        }
    }

    /// Discover the plugin tier alone, faults and all — the one walk the two constructors
    /// above and `afkd plugins` share. It lives here rather than in `plugins` because the
    /// built-in vocabulary a manifest may not shadow is the registry's own fact.
    pub(crate) fn discover_plugins() -> (Plugins, Vec<ConfigError>) {
        Plugins::discover(Self::builtin_kinds().as_builtins())
    }

    /// [`Self::discover_plugins`] over an **explicit** root: what `afkd install` validates a
    /// staged plugin through, and what it reads the already-installed kind vocabulary from.
    ///
    /// The built-in collision set is the same one discovery uses, so a staged manifest
    /// shadowing `interval` is refused in staging by exactly the rule that would have
    /// refused it once placed — the registry stays the one place a kind is registered.
    pub(crate) fn load_plugins_from(root: &Path) -> (Plugins, Vec<ConfigError>) {
        Plugins::load_from(root, Self::builtin_kinds().as_builtins())
    }

    /// The compiled-in kind vocabulary discovery refuses a manifest from shadowing. Built
    /// from a throwaway [`Self::builtin`] so the two can never disagree — the registry
    /// stays the one place a kind is registered.
    fn builtin_kinds() -> BuiltinKinds {
        let builtin = Self::builtin();
        let mut triggers: Vec<&'static str> = builtin.triggers.keys().copied().collect();
        let mut workers: Vec<&'static str> = builtin.workers.keys().copied().collect();
        triggers.sort_unstable();
        workers.sort_unstable();
        BuiltinKinds { triggers, workers }
    }

    /// The provider for worker kind `kind` — a compiled-in factory, or an installed
    /// plugin's declaration.
    fn worker(&self, kind: &str) -> Option<WorkerProvision<'_>> {
        match self.workers.get(kind).copied() {
            Some(factory) => Some(WorkerProvision::Builtin(factory)),
            None => self.plugins.worker(kind).map(WorkerProvision::Plugin),
        }
    }

    /// The provider for trigger kind `kind` — a compiled-in factory, or an installed
    /// plugin's declaration.
    pub(crate) fn trigger(&self, kind: &str) -> Option<TriggerProvision<'_>> {
        match self.triggers.get(kind).copied() {
            Some(factory) => Some(TriggerProvision::Builtin(factory)),
            None => self.plugins.trigger(kind).map(TriggerProvision::Plugin),
        }
    }

    /// This registry with `kind`'s compiled-in factory replaced by `factory`: how a test
    /// sees the [`ServiceCtx`] a build hands each trigger.
    #[cfg(test)]
    pub(crate) fn with_trigger(mut self, kind: &'static str, factory: TriggerFactory) -> Self {
        self.triggers.insert(kind, factory);
        self
    }

    /// The plugin declaration for trigger kind `kind`, if a plugin provides it — the seam
    /// `build_service` folds a plugin trigger's declared host requirements in through
    /// (ADR-0014 §7's data-not-downcast rule, applied to the manifest).
    pub(crate) fn plugin_trigger(&self, kind: &str) -> Option<&PluginKind> {
        self.plugins.trigger(kind)
    }

    /// The declaration for command `verb` on plugin `name`, if it declares one — the seam
    /// a `run_plugin NAME VERB` step resolves through, at load and at dispatch alike.
    pub(crate) fn plugin_command(&self, name: &str, verb: &str) -> Option<&PluginKind> {
        self.plugins.command(name, verb)
    }

    /// Every command the installed providers supply, keyed `(plugin, verb)` — the
    /// snapshot [`PluginCommandAdapter`](crate::plugincommand::PluginCommandAdapter) is
    /// built over.
    pub(crate) fn plugin_commands(&self) -> &BTreeMap<(String, String), PluginKind> {
        self.plugins.commands()
    }

    /// Every proto 2 provider that declares actions or withables, keyed by install name —
    /// the snapshot [`PluginCallAdapter`](crate::plugincall::PluginCallAdapter) is built
    /// over.
    pub(crate) fn plugin_action_providers(&self) -> &BTreeMap<String, ActionProvider> {
        self.plugins.action_providers()
    }

    /// Every verb plugin `name` declares, sorted — the candidate set for a
    /// "did you mean …?" on an unknown verb. Scoped to the one plugin: another plugin's
    /// verb is not a usable hint, because the name is half of the reference.
    pub(crate) fn command_verbs(&self, name: &str) -> Vec<&str> {
        self.plugins.command_verbs(name)
    }

    /// The registered worker kinds, sorted — the candidate set for a
    /// "did you mean …?" hint on an unknown worker kind. Built-ins **and** whatever is
    /// installed, so a plugin kind's typo gets the same hint a built-in's does.
    pub(crate) fn worker_kinds(&self) -> Vec<&str> {
        let mut kinds: Vec<&str> = self.workers.keys().copied().collect();
        kinds.extend(self.plugins.worker_kinds());
        kinds.sort_unstable();
        kinds
    }

    /// The registered trigger kinds, sorted — the candidate set for a
    /// "did you mean …?" hint on an unknown trigger kind. Built-ins **and** whatever is
    /// installed.
    pub(crate) fn trigger_kinds(&self) -> Vec<&str> {
        let mut kinds: Vec<&str> = self.triggers.keys().copied().collect();
        kinds.extend(self.plugins.trigger_kinds());
        kinds.sort_unstable();
        kinds
    }

    /// The installed plugin named `name`, if one is — the seam a `plugin NAME { … }`
    /// block resolves its name through. Reads the **carried** tier, never the filesystem,
    /// so `validate` and `doctor` stay hermetic (ADR-0082 §8).
    pub(crate) fn installed_plugin(&self, name: &str) -> Option<&InstalledPlugin> {
        self.plugins.installed_by_name(name)
    }

    /// The installed plugin a v2 config names by its install name `install` — the seam a
    /// v2 companion resolves through. Not [`Self::installed_plugin`]: a flat `webui/` is
    /// `webui` to a v1 `plugin` block but `@local/webui` to a v2 config. Carried-only,
    /// like its neighbour.
    pub(crate) fn installed_by_install_name(&self, install: &str) -> Option<&InstalledPlugin> {
        self.plugins.installed_by_install_name(install)
    }

    /// Every installed plugin's name — the candidate set for a "did you mean …?" hint on
    /// a `plugin` block. **Installed** names only: a companion is configured by what is
    /// on this host, so naming a compiled-in kind would be a worse hint than none.
    pub(crate) fn plugin_names(&self) -> Vec<&str> {
        self.plugins.installed_names()
    }

    /// Each installed plugin's name paired with the `skills` directory it supplies
    /// (ADR-0082 amendment) — the plugin tier the skill wiring attaches to a
    /// [`SkillPrep`](afkd_engine::skills::SkillPrep), so a config can name
    /// `<plugin>/<skill>`. Reads the **carried** tier, never the filesystem: the walk that
    /// found the plugins is the only thing that touched disk.
    pub(crate) fn plugin_skill_roots(&self) -> Vec<(String, PathBuf)> {
        self.plugins.skill_roots()
    }

    /// Every `<plugin>/<skill>` name the installed plugins supply — the set `validate`
    /// raises no unbundled-skill note over. Carried-only like the rest, so `validate`
    /// stays hermetic (ADR-0082 §8).
    pub(crate) fn plugin_skill_names(&self) -> Vec<String> {
        self.plugins.skill_names()
    }

    /// The installed plugins as a config language v2 load takes them (ADR-0083) — carried,
    /// like every other plugin fact here, never rediscovered.
    pub(crate) fn lang_plugins(&self) -> Vec<afkd_lang::InstalledPlugin> {
        self.plugins.lang_installed()
    }

    /// The schemas of the installed proto 2 plugins, keyed by the install names
    /// [`Self::lang_plugins`] gives: what a v2 config's checker reads of them.
    pub(crate) fn lang_schemas(&self) -> BTreeMap<String, afkd_lang::PluginSchema> {
        self.plugins.lang_schemas()
    }

    /// Each installed plugin whose manifest still declares `[[value]]`s, which are not
    /// read: what a v2 config load warns about ([`Plugins::ignored_value_manifests`]).
    pub(crate) fn ignored_value_manifests(&self) -> Vec<(PathBuf, String, Vec<String>)> {
        self.plugins.ignored_value_manifests()
    }

    /// The [`SettingsSchema`] for **this** registry: the built-in tables, plus the
    /// duration keys every installed plugin kind declares.
    pub(crate) fn schema(&self) -> RegistrySchema<'_> {
        RegistrySchema::over(&self.plugins)
    }
}

/// The compiled-in kind vocabulary, owned, so [`Builtins`] can borrow it for the length of
/// one discovery walk.
struct BuiltinKinds {
    triggers: Vec<&'static str>,
    workers: Vec<&'static str>,
}

impl BuiltinKinds {
    fn as_builtins(&self) -> Builtins<'_> {
        Builtins {
            triggers: &self.triggers,
            workers: &self.workers,
        }
    }
}

/// The manifest path a discovery fault locates at. Every fault discovery raises is a
/// [`ConfigError::PluginManifest`]; the `_` arm exists only because the type is open.
fn manifest_path_of(error: &ConfigError) -> PathBuf {
    match error {
        ConfigError::PluginManifest { path, .. } => path.clone(),
        _ => PathBuf::new(),
    }
}

/// The `kind → duration-typed settings keys` map (ADR-0028 amendment): the second
/// vendor-aware table, beside the registry it mirrors.
///
/// Each entry names a declaration the provider owns, next to the reader that consumes those
/// keys. The core learns only *that* a key is a duration, so the reload can compare
/// `every "1m"` against `every "60s"` by value while every other opaque scalar keeps its
/// spelling as its identity. A kind that reads no duration says `&[]` — declared, not
/// omitted, and `every_registered_kind_declares_its_duration_keys` is what keeps the two
/// tables in step.
const TRIGGER_DURATION_KEYS: &[(&str, &[&str])] = &[
    (INTERVAL_KIND, afkd_config::INTERVAL_DURATION_KEYS),
    (FSWATCH_KIND, afkd_config::FSWATCH_DURATION_KEYS),
    // The four wall-clock/inbound built-ins carry times of day, weekday tokens, a listen
    // address and a secret id — no duration among them.
    (DAILY_KIND, &[]),
    (HOURLY_KIND, &[]),
    (MONTHLY_KIND, &[]),
    (WEBHOOK_KIND, &[]),
    // A `manual` trigger has no settings at all.
    (MANUAL_KIND, &[]),
];

/// The worker half of [`TRIGGER_DURATION_KEYS`]. Neither registered worker declares one:
/// an agent's `timeout` is a typed core field, never a setting.
const WORKER_DURATION_KEYS: &[(&str, &[&str])] = &[
    (afkd_claude::WORKER_KIND, afkd_claude::DURATION_KEYS),
    (afkd_codex::WORKER_KIND, afkd_codex::DURATION_KEYS),
];

/// The production [`SettingsSchema`]: the two tables above, looked up by kind. A ZST, since a
/// declaration is `&'static` data — which is why [`reconcile`](crate::reconcile::reconcile)
/// can take a schema and still be pure, and why it never needs the registry itself.
pub(crate) struct BuiltinSchema;

/// The one [`BuiltinSchema`] value, so [`RegistrySchema`]'s fall-through can borrow it for
/// `'static` rather than from a temporary.
static BUILTIN_SCHEMA: BuiltinSchema = BuiltinSchema;

impl SettingsSchema for BuiltinSchema {
    fn trigger_duration_keys(&self, kind: &str) -> &[&str] {
        lookup(TRIGGER_DURATION_KEYS, kind)
    }

    fn worker_duration_keys(&self, worker_kind: &str) -> &[&str] {
        // `Config`'s agents carry an empty `worker_kind` until `resolved_agents` defaults it,
        // and that default is the app's fact, not the core's.
        let kind = match worker_kind.is_empty() {
            true => crate::DEFAULT_WORKER_KIND,
            false => worker_kind,
        };
        lookup(WORKER_DURATION_KEYS, kind)
    }
}

/// The [`SettingsSchema`] a **registry** answers with: [`BuiltinSchema`]'s two tables,
/// widened by whatever duration keys the installed plugins declare (ADR-0082 §8).
///
/// It **precomputes** its borrowed view at [`ProviderRegistry::schema`] time rather than
/// reading the manifests per call: a manifest's `durations` is a `Vec<String>`, which
/// yields `&[String]`, and there is no coercion from that to the trait's `&[&str]`. The
/// borrowed slices it holds outlive each `&self` borrow, so slice covariance does the rest.
///
/// A kind no plugin declares falls through to the built-in tables, and a kind nobody
/// registered to `&[]` — today's byte-compare, unchanged.
pub(crate) struct RegistrySchema<'a> {
    trigger_durations: HashMap<&'a str, Vec<&'a str>>,
    worker_durations: HashMap<&'a str, Vec<&'a str>>,
}

impl<'a> RegistrySchema<'a> {
    /// Walk the plugin tier once, borrowing each declared duration key.
    fn over(plugins: &'a Plugins) -> Self {
        let view = |decls: &mut dyn Iterator<Item = (&'a str, &'a crate::plugins::PluginKind)>| {
            decls
                .map(|(kind, decl)| (kind, decl.durations.iter().map(String::as_str).collect()))
                .collect()
        };
        Self {
            trigger_durations: view(&mut plugins.trigger_declarations()),
            worker_durations: view(&mut plugins.worker_declarations()),
        }
    }
}

impl SettingsSchema for RegistrySchema<'_> {
    fn trigger_duration_keys(&self, kind: &str) -> &[&str] {
        match self.trigger_durations.get(kind) {
            Some(keys) => keys,
            None => BUILTIN_SCHEMA.trigger_duration_keys(kind),
        }
    }

    fn worker_duration_keys(&self, worker_kind: &str) -> &[&str] {
        // The same empty-kind default `BuiltinSchema` applies: `Config`'s agents carry an
        // empty `worker_kind` until `resolved_agents` defaults it.
        let kind = match worker_kind.is_empty() {
            true => crate::DEFAULT_WORKER_KIND,
            false => worker_kind,
        };
        match self.worker_durations.get(kind) {
            Some(keys) => keys,
            None => BUILTIN_SCHEMA.worker_duration_keys(kind),
        }
    }
}

/// The declaration for `kind`, or `&[]` for a kind no provider registered — today's
/// byte-compare, by construction.
fn lookup(table: &'static [(&str, &[&str])], kind: &str) -> &'static [&'static str] {
    table
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, keys)| *keys)
        .unwrap_or(&[])
}

/// Validate a `trigger <kind> { … }` / `worker <kind> { … }` block against what the
/// plugin's manifest declares — the **one** helper both the trigger and the worker path
/// call, so an unknown or missing setting in a plugin block raises the byte-identical
/// fault shape a built-in kind raises.
///
/// It is exactly what a built-in provider does, read from a manifest instead of a
/// compiled-in table: [`SettingsTree::reject_unknown`] with the declared vocabulary and
/// cardinality (so a typo gets the same `suggest::nearest` hint), then one
/// [`SettingsTree::require_present`] per required key (so an omission points at the
/// block's own opening brace instead of line 0).
///
/// And it is that at **every** level: a manifest declares its nested vocabulary by dotted
/// path, so a `trigger linear { on_done { add_labl "x" } }` is judged by the `on_done`
/// table exactly as the top level is judged by the kind's — the same descent the built-in
/// forge triggers do over their own lifecycle bodies.
fn validate_plugin_settings(
    decl: &PluginKind,
    settings: &SettingsTree,
    kind: &str,
) -> Result<(), ConfigError> {
    validate_level(decl, settings, kind, "")
}

/// One level of [`validate_plugin_settings`]' descent: the tree at `path`, judged by the
/// vocabulary declared for `path`, then each nested block it carries.
///
/// First fault wins, in source order within a level and depth-first below it, so an
/// operator meets the outermost problem first. A nested block written under a key with no
/// `[[block]]` declaring it is a fault of its own rather than a pass-through: that is
/// `docs/plugins.md`'s "declare nothing and your kind's block must be empty" rule extended
/// downward, and an **empty** such block is the same fault, because the block was written.
fn validate_level(
    decl: &PluginKind,
    tree: &SettingsTree,
    kind: &str,
    path: &str,
) -> Result<(), ConfigError> {
    // Total rather than a panic: the descent below only enters a declared path, so `None`
    // is unreachable here, and this crate denies `expect_used`.
    let vocab = decl.vocab_at(path).unwrap_or_default();
    tree.reject_unknown(&vocab.allowed(), &vocab.repeatable())
        .map_err(|e| invalid_setting(kind, e))?;
    for key in vocab.required() {
        // At a nested level this stamps that block's own opening brace, so a required key
        // missing from a written `on_done { … }` faults at the inner brace, never line 0.
        tree.require_present(key)
            .map_err(|e| invalid_setting(kind, e))?;
    }
    for entry in tree.entries() {
        let Some(block) = entry.block.as_ref() else {
            continue;
        };
        let child = plugins::child_path(path, &entry.key);
        if decl.vocab_at(&child).is_none() {
            return Err(invalid_setting(
                kind,
                SettingsError {
                    key: entry.key.clone(),
                    line: entry.line,
                    problem: format!(
                        "setting `{}` takes no block; the plugin declares no \
                         `[[block]]` for `{child}`",
                        entry.key
                    ),
                },
            ));
        }
        validate_level(decl, block, kind, &child)?;
    }
    Ok(())
}

/// Validate every `plugin NAME { … }` block in `config` against what is installed
/// (ADR-0082 §1), collecting **every** fault: four bad blocks card as four.
///
/// Three checks, in the order an operator meets them — is it installed, is it the shape a
/// `plugin` block configures, and are its keys the ones its manifest declares. The third
/// is [`validate_plugin_settings`] **verbatim**, which is what makes a companion's block
/// fault byte-identically to a provider's: one wording, one suggestion machine, one
/// line-stamping, for both.
///
/// Nothing here reads the filesystem or spawns: the registry is carried and the manifest
/// was read at discovery, so `validate` and `doctor` stay hermetic (ADR-0082 §8).
pub(crate) fn validate_plugin_blocks(
    providers: &ProviderRegistry,
    config: &Config,
) -> Vec<ConfigError> {
    config
        .plugins
        .iter()
        .filter_map(|block| match providers.installed_plugin(&block.name) {
            None => Some(ConfigError::UnknownPlugin {
                suggestion: afkd_config::nearest_keyword(&block.name, &providers.plugin_names()),
                name: block.name.clone(),
                line: block.line,
            }),
            // `config` is `Some` iff the shape is a companion, so the absence *is* the
            // shape fault — no second reading of `shape` that could disagree with it.
            Some(InstalledPlugin {
                config: None,
                shape,
                ..
            }) => Some(ConfigError::PluginNotCompanion {
                name: block.name.clone(),
                shape: shape.to_string(),
                line: block.line,
            }),
            Some(InstalledPlugin {
                config: Some(decl), ..
            }) => validate_plugin_settings(decl, &block.settings, &block.name).err(),
        })
        .collect()
}

/// Validate every `run_plugin NAME VERB { … }` step in `config` against what is
/// installed (ADR-0082, amending §3), collecting **every** fault: four bad steps card
/// as four.
///
/// Four checks, in the order an operator meets them — is the plugin installed, is it the
/// shape that supplies a command, does it declare that verb, and is the bag the vocabulary
/// the verb declares. The fourth is [`validate_plugin_settings`] **verbatim**, which is
/// what gives a command bag the same per-key `path:line` fault, the same did-you-mean and
/// the same nested-block rule a `trigger` block gets — the `[[command]]` table lowers to a
/// [`PluginKind`], so there is no second validator to drift.
///
/// This is why the grammar can stay closed (ADR-0082 §3): `run_plugin` parses identically
/// on every host, and *installation* is judged here, at load, with no filesystem read and
/// nothing spawned — so `validate` and `doctor` stay hermetic (§8/§12).
pub(crate) fn validate_plugin_commands(
    providers: &ProviderRegistry,
    config: &Config,
) -> Vec<ConfigError> {
    let mut errors = Vec::new();
    for workflow in &config.workflows {
        check_plugin_commands(providers, &workflow.steps, &mut errors);
    }
    for service in &config.services {
        for body in service.bodies() {
            check_plugin_commands(providers, body, &mut errors);
        }
    }
    errors
}

/// Walk `steps` — every nested body and every guard leaf — pushing one fault per
/// `run_plugin` step that does not resolve.
///
/// A `run_workflow` target is **not** followed: every workflow body is walked in its own
/// right by [`validate_plugin_commands`], so following one would card the same step twice
/// (and would need a cycle guard to terminate).
fn check_plugin_commands(
    providers: &ProviderRegistry,
    steps: &[Step],
    errors: &mut Vec<ConfigError>,
) {
    for step in steps {
        match step {
            Step::RunPlugin { .. } => errors.extend(plugin_command_error(providers, step)),
            // Both branches, and the guard: a `run_plugin` leaf inside an `if`'s
            // condition is dispatched exactly like one in a body.
            Step::If {
                guard,
                body,
                else_body,
            } => {
                check_plugin_command_guard(providers, guard, errors);
                check_plugin_commands(providers, body, errors);
                check_plugin_commands(providers, else_body, errors);
            }
            Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InSandbox { body, .. }
            | Step::InParallel { body }
            | Step::InEnv { body, .. }
            // Dead post-expansion (the loop pass leaves no `foreach` in a lowered
            // `Config`), walked anyway so the check never fails open if that
            // invariant regresses.
            | Step::ForEach { body, .. } => check_plugin_commands(providers, body, errors),
            // v2 code holds no `run_plugin`: a plugin action is a call the `afkd_lang`
            // checker resolves against the plugin's manifest at load, so an unknown action
            // never reaches this pass.
            Step::Code { .. } => {}
            _ => {}
        }
    }
}

/// [`check_plugin_commands`]' guard arm: every command leaf of an expression, through
/// `not`/`&&`/`||`.
fn check_plugin_command_guard(
    providers: &ProviderRegistry,
    guard: &Guard,
    errors: &mut Vec<ConfigError>,
) {
    match guard {
        Guard::Cmd(step) => errors.extend(plugin_command_error(providers, step)),
        Guard::Not(inner) => check_plugin_command_guard(providers, inner, errors),
        Guard::And(lhs, rhs) | Guard::Or(lhs, rhs) => {
            check_plugin_command_guard(providers, lhs, errors);
            check_plugin_command_guard(providers, rhs, errors);
        }
    }
}

/// Resolve one step against the installed plugins, returning the fault it earns — or
/// `None` when it resolves, or is not a `run_plugin` at all.
fn plugin_command_error(providers: &ProviderRegistry, step: &Step) -> Option<ConfigError> {
    let Step::RunPlugin {
        name,
        verb,
        props,
        line,
    } = step
    else {
        return None;
    };
    let Some(installed) = providers.installed_plugin(name) else {
        return Some(ConfigError::UnknownPlugin {
            suggestion: afkd_config::nearest_keyword(name, &providers.plugin_names()),
            name: name.clone(),
            line: *line,
        });
    };
    // Shape before verb: a companion or a conf pack declares no `[[command]]` at all, so
    // "unknown command" would send the operator hunting for a spelling that can never
    // exist. `Shape` is read off what was installed, never re-derived.
    if installed.shape != Shape::Provider {
        return Some(ConfigError::NotACommandProvider {
            name: name.clone(),
            shape: installed.shape.to_string(),
            line: *line,
        });
    }
    let Some(decl) = providers.plugin_command(name, verb) else {
        return Some(ConfigError::UnknownPluginCommand {
            suggestion: afkd_config::nearest_keyword(verb, &providers.command_verbs(name)),
            plugin: name.clone(),
            verb: verb.clone(),
            line: *line,
        });
    };
    // The bag, judged exactly as a `trigger` block is. The `kind` the fault is worded
    // with is `<plugin> <verb>`, so an operator reading "invalid setting for `linear
    // comment`" knows which of a plugin's verbs they mis-spelled a key on.
    validate_plugin_settings(decl, props, &format!("{name} {verb}")).err()
}

/// Resolve every companion the config runs into the spec the daemon runs it by
/// (ADR-0082 §1/§7) — the registry+config fold the supervisor is handed, so
/// [`companion`](crate::companion) itself never learns what a registry is. A v1 config
/// runs one per `plugin NAME { … }` block; a v2 config runs every installed companion, its
/// [`Config::companions`] (lang-v2 §16.1).
///
/// Read at boot and again on every reload, and the reload's whole diff is over what this
/// returns: a v1 block's settings are lowered to JSON **after** its declared duration
/// scalars are canonicalized, so `refresh 1m` and `refresh 60s` produce the same
/// [`CompanionSpec`] and a respelling does not bounce a child. That canonicalization is
/// deliberately local rather than [`afkd_config::canonicalize_durations`]'s: that function
/// keys its lookup on a *kind* through [`SettingsSchema`], and a companion has none. A v2
/// companion's settings are typed values already, a duration its milliseconds, so the same
/// holds with nothing to canonicalize.
///
/// A block naming nothing installed, or naming a shape that is not a companion, is
/// **skipped**: [`validate_plugin_blocks`] already refused that config on both the boot and
/// the reload path, so the arm is unreachable and skipping keeps this function total.
pub(crate) fn companion_specs(providers: &ProviderRegistry, config: &Config) -> Vec<CompanionSpec> {
    let blocks = config.plugins.iter().filter_map(|block| {
        let installed = providers.installed_plugin(&block.name)?;
        let decl = installed.config.as_ref()?;
        let mut settings = block.settings.clone();
        let durations: Vec<&str> = decl.durations.iter().map(String::as_str).collect();
        afkd_config::canonicalize_tree(&mut settings, &durations);
        Some(CompanionSpec {
            name: block.name.clone(),
            exec: decl.exec.clone(),
            dir: installed.dir.clone(),
            proto: decl.proto,
            settings: pluginworker::settings_json(decl, &settings),
        })
    });
    // Each v2 companion was listed from this registry's `lang_installed`, which this lookup
    // inverts, so every one resolves, flat or scoped; the skip only keeps the fold total
    // against a registry other than the one the config was loaded against.
    let installed = config.companions.iter().filter_map(|companion| {
        let installed = providers.installed_by_install_name(&companion.install)?;
        let decl = installed.config.as_ref()?;
        let schema = installed.schema.as_ref().and_then(|s| s.config.as_ref());
        Some(CompanionSpec {
            name: companion.install.clone(),
            exec: decl.exec.clone(),
            dir: installed.dir.clone(),
            proto: decl.proto,
            settings: typed_settings(schema, &companion.settings),
        })
    });
    blocks.chain(installed).collect()
}

/// A proto 2 plugin's settings as JSON: what is `written`, typed by `schema` as a proto 2
/// action's arguments are, and the schema's default for each key it leaves out. A key with
/// neither is omitted, and so is a written key the schema does not hold; no schema gives
/// `{}`.
///
/// Two callers: a v2 companion's `hello` settings (lang-v2 §16.4), by its manifest's
/// `[config]` schema — a companion with none had its file warned about and ignored — and
/// a v2 plugin agent's `run` settings (§9.1), by its kind's own keys.
///
/// A written value that does not fit its key is omitted too, never a panic: the checker
/// typed every value against the same schema and refused a jitter in a settings file or
/// an agent block, so that arm is unreachable.
fn typed_settings(
    schema: Option<&afkd_lang::schema::Schema>,
    written: &[(String, afkd_lang::ir::SettingValue)],
) -> serde_json::Value {
    let mut settings = serde_json::Map::new();
    for key in schema.map(|s| s.keys.as_slice()).unwrap_or_default() {
        let value = match written.iter().find(|(name, _)| *name == key.name) {
            Some((_, value)) => setting_value(value),
            None => key.default.clone(),
        };
        if let Some(json) = value.and_then(|v| pluginaction::to_json(&v, &key.ty)) {
            settings.insert(key.name.clone(), json);
        }
    }
    serde_json::Value::Object(settings)
}

/// A setting a companion's file writes, as the value [`pluginaction::to_json`] types: an
/// enum word as its text. `None` for what a settings file cannot hold.
fn setting_value(value: &afkd_lang::ir::SettingValue) -> Option<afkd_lang::Value> {
    use afkd_lang::ir::SettingValue;
    Some(match value {
        SettingValue::Value(value) => value.clone(),
        SettingValue::Word(word) => afkd_lang::Value::Str(word.clone()),
        SettingValue::List(items) => {
            afkd_lang::Value::List(items.iter().map(setting_value).collect::<Option<_>>()?)
        }
        SettingValue::Tree(settings) => afkd_lang::Value::Map(
            settings
                .entries
                .iter()
                .map(|s| Some((s.key.clone(), setting_value(&s.value)?)))
                .collect::<Option<_>>()?,
        ),
        SettingValue::Jitter(..) | SettingValue::Ref(_) | SettingValue::Code(_) => return None,
    })
}

/// Build the trigger for a plugin-provided kind (ADR-0082 §6): validate its block against
/// the manifest, then assemble the unit-drive spine over the plugin's own executable, with
/// the service's trigger `hooks` for it to run (lang-v2 §13.8).
///
/// Only a proto 1 kind's block is validated here. A proto 2 kind is a v2 service's, whose
/// block the checker already typed against the manifest — and whose map settings lower to
/// nested blocks the flat proto 1 vocabulary would refuse.
///
/// It **claims a unit** (`provides_claim: true`) and **prepares scratch**: the plugin
/// hands work items over as data and the spine writes their files — the `task.md` entry
/// under the untrusted-text frame — as every claim-bearing trigger's spine does.
///
/// Nothing spawns here. The child is started lazily at the first poll of an arming, so
/// `validate` and `doctor` (which build through this same path) stay hermetic and never
/// run a stranger's binary, and a missing executable is the named drive-time fault rather
/// than a config error.
pub(crate) fn plugin_trigger_factory(
    decl: &PluginKind,
    settings: &SettingsTree,
    hooks: &[TriggerHook],
    ctx: &ServiceCtx,
    process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    if decl.proto == plugins::PROTO_V1 {
        validate_plugin_settings(decl, settings, &decl.kind)?;
    }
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
        // The trigger's own diagnostics to the service scrollback and a non-run status
        // signal, the shared dir-naming clock, the per-attempt `run.log`/`trace.jsonl`,
        // the claim journal, the lane, the `persist_runs false` temp scratch and its
        // disposal, and the free-space floor — which gates this claim-bearing trigger
        // only, never a keyless one.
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
        warnings: Vec::new(),
    })
}

/// The vendor-blind worker router: dispatches a [`WorkerTask`] to the provider
/// registered for its `worker_kind`. Part of the registry, so all routing lives
/// in this one wiring crate (ADR-0006 §6).
struct WorkerRouter {
    workers: HashMap<String, Box<dyn Worker + Send + Sync>>,
}

impl Worker for WorkerRouter {
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        match self.workers.get(&task.worker_kind) {
            Some(worker) => worker.run(task),
            // Unreachable in practice: every agent's kind was validated at wiring
            // (an unknown one is a ConfigError before any run). Defensive only.
            None => Ok(RunOutcome::NoReply),
        }
    }

    fn blank_reply_fields(&self, worker_kind: &str) -> BTreeMap<String, afkd_lang::Value> {
        self.workers
            .get(worker_kind)
            .map(|worker| worker.blank_reply_fields(worker_kind))
            .unwrap_or_default()
    }
}

/// The Claude worker provider's factory: validate the agents' settings, gather the
/// concrete worker's standalone host-readiness declaration (ADR-0014 §7) while its
/// type is still known, then box it — mapping a bad setting to a configuration
/// error.
fn claude_worker_factory(
    agents: &[&Agent],
    process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltWorker, ConfigError> {
    use afkd_engine::readiness::DeclaresHostNeeds;
    let (worker, warnings) = afkd_claude::build_worker(agents, Arc::clone(process_groups))
        .map_err(|e| invalid_setting(afkd_claude::WORKER_KIND, e))?;
    // Capture the requirement DATA here, at the construct boundary: the concrete
    // `ClaudeWorker` implements the standalone `DeclaresHostNeeds`, but the boxed
    // `dyn Worker` below cannot (Worker no longer supertraits it).
    let requirements = worker.host_requirements();
    Ok((Box::new(worker), requirements, warnings))
}

/// The Codex worker provider's factory: validate the agents' settings, gather the
/// concrete worker's standalone host-readiness declaration (ADR-0014 §7) while its
/// type is still known, then box it — mapping a bad setting to a configuration
/// error.
///
/// It resolves the session map itself (`~/.local/state/afkd/codex-sessions.json`), the
/// same "the factory reaches a crate-level per-home fact" shape [`claim_tracker`]
/// uses, because the [`WorkerFactory`] fn-pointer signature takes no extra argument.
/// The call is unconditional: a home that will not resolve degrades to "every
/// conversation cold-starts", and the `validate`/`doctor` build is write-free for a
/// simpler reason than a flag — it never runs an agent, so the map is never read or
/// written. Codex raises no [`ConfigWarning`]s (it keeps no model catalog), so the
/// warning vector is always empty.
fn codex_worker_factory(
    agents: &[&Agent],
    process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltWorker, ConfigError> {
    use afkd_engine::readiness::DeclaresHostNeeds;
    let worker = afkd_codex::build_worker(
        agents,
        Arc::clone(process_groups),
        crate::codex_sessions_path().ok(),
    )
    .map_err(|e| invalid_setting(afkd_codex::WORKER_KIND, e))?;
    // Capture the requirement DATA here, at the construct boundary: the concrete
    // `CodexWorker` implements the standalone `DeclaresHostNeeds`, but the boxed
    // `dyn Worker` below cannot (Worker no longer supertraits it).
    let requirements = worker.host_requirements();
    Ok((Box::new(worker), requirements, Vec::new()))
}

/// The built-in interval trigger's factory: read `every` (a fixed duration or a
/// `2m..3m` range sampled per cycle, required) and build the trigger.
/// A malformed or out-of-bounds `every` is a config error, like every other
/// duration key.
fn interval_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    // `interval`'s reject seam (ADR-0069): unlike the other kinds it has no typed config
    // reader, so the whitelist (and `every`'s presence) is applied here, before anything
    // is read — a misspelled `catch_upp` must not silently keep the old behaviour on the
    // service that asked to leave it.
    interval_config(settings).map_err(|e| invalid_setting(INTERVAL_KIND, e))?;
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
        warnings: Vec::new(),
    })
}

/// The built-in `daily` wall-clock trigger's factory (ADR-0016 §2/§7): validate the
/// `at`/`days`/`timezone` settings through the config layer, lower the day ordinals
/// to the engine's [`Weekday`], and assemble a [`DailyTrigger`] wired to the real
/// system [`SystemWallClock`] (the composition root is the one place the system
/// calendar adapter is named).
fn daily_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = daily_config(settings).map_err(|e| invalid_setting(DAILY_KIND, e))?;
    let schedule = DailySchedule::new(cfg.at, days_to_weekdays(&cfg.days), cfg.timezone);
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    let mut trigger = DailyTrigger::new(schedule, Box::new(SystemWallClock::new()), base)
        .with_report(ctx.report.clone());
    if let Some(due) = due_tracker(settings, ctx, DAILY_KIND)? {
        trigger = trigger.with_due(due);
    }
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: false,
        manual: false,
        provides_claim: false,
        warnings: Vec::new(),
    })
}

/// The built-in `hourly` wall-clock trigger's factory (ADR-0016 §2/§7): validate the
/// `at`/`between`/`days`/`timezone` settings, lower the day ordinals, and assemble an
/// [`HourlyTrigger`] wired to the real system [`SystemWallClock`].
fn hourly_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = hourly_config(settings).map_err(|e| invalid_setting(HOURLY_KIND, e))?;
    let schedule = HourlySchedule::new(
        cfg.at,
        cfg.between,
        days_to_weekdays(&cfg.days),
        cfg.timezone,
    );
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    let mut trigger = HourlyTrigger::new(schedule, Box::new(SystemWallClock::new()), base)
        .with_report(ctx.report.clone());
    if let Some(due) = due_tracker(settings, ctx, HOURLY_KIND)? {
        trigger = trigger.with_due(due);
    }
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: false,
        manual: false,
        provides_claim: false,
        warnings: Vec::new(),
    })
}

/// The built-in `monthly` wall-clock trigger's factory (ADR-0048, ADR-0054): validate
/// the `day`/`at`/`timezone` settings through the config layer and assemble a
/// [`MonthlyTrigger`] wired to the real system [`SystemWallClock`]. A numeric `day`
/// that overshoots short months (`> 28`), or a `fifth-<weekday>` ordinal that does the
/// same, is accepted but earns a non-fatal [`ConfigWarning::MonthlyDayOvershoot`] /
/// [`ConfigWarning::MonthlyOrdinalOvershoot`] — built **here**, where the service name
/// is known (via `ctx.service_name`), from the overshoot data the config exposes; its
/// `file` is left empty and stamped at the `collect_wiring_errors` seam, mirroring the
/// worker-warning split. `last` and `last-<weekday>` never overshoot, so they raise none.
fn monthly_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = monthly_config(settings).map_err(|e| invalid_setting(MONTHLY_KIND, e))?;
    let overshoot = cfg.overshoot_days();
    let overshoot_ordinals = cfg.overshoot_ordinals();
    let day_line = cfg.day_line;
    let ordinals = ordinal_days(&cfg.ordinals);
    let schedule = MonthlySchedule::new(cfg.at, cfg.days, cfg.last, ordinals, cfg.timezone);
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    let mut warnings = Vec::new();
    if !overshoot.is_empty() {
        warnings.push(ConfigWarning::MonthlyDayOvershoot {
            service: ctx.service_name.clone(),
            days: overshoot,
            line: day_line,
            file: PathBuf::new(),
        });
    }
    if !overshoot_ordinals.is_empty() {
        warnings.push(ConfigWarning::MonthlyOrdinalOvershoot {
            service: ctx.service_name.clone(),
            tokens: overshoot_ordinals,
            line: day_line,
            file: PathBuf::new(),
        });
    }
    let mut trigger = MonthlyTrigger::new(schedule, Box::new(SystemWallClock::new()), base)
        .with_report(ctx.report.clone());
    if let Some(due) = due_tracker(settings, ctx, MONTHLY_KIND)? {
        trigger = trigger.with_due(due);
    }
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: false,
        manual: false,
        provides_claim: false,
        warnings,
    })
}

/// The built-in `fswatch` filesystem trigger's factory (ADR-0016 §3/§6/§7): validate
/// the `paths`/`events`/`glob`/`ignore`/`debounce` settings through the config layer,
/// lower the event tokens to the engine's [`EventKind`], anchor the glob/ignore
/// filter at the resolved watched roots (each `paths` entry) so `glob` is relative
/// to `paths` — not the service root — and assemble a [`WatchTrigger`] over the real
/// system file-watch source ([`LazyFsWatch`]).
///
/// The watched roots are the service `root` joined with each `paths` entry: a
/// **relative** entry resolves against the service root, and an **absolute** one is
/// used as written (`Path::join` discards the left side), whatever `work_dir` says. An
/// entry may name a single **file**, which the adapter watches through its containing
/// directory so an editor's rename-over-temp save does not kill the watch, and whose
/// events the filter anchors on that file's own name.
///
/// The source is **lazy**: the OS watch — and thus the **absent-root check**
/// (ADR-0016 §9) — happens at arm time inside the supervisor's drive loop, not here,
/// so this factory stays FS-free and the shared `build_services` path keeps offline
/// `validate` hermetic (ADR-0010). A watch that cannot arm **faults** the service
/// (the supervisor parks it `Crashed` with the reason), rather than leaving it armed
/// and idle. The debounce quiet window is timed on the same real [`SystemClock`] the
/// supervisor waits on (handed in as an `Arc` the debounce timer thread shares).
fn fswatch_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = fswatch_config(settings).map_err(|e| invalid_setting(FSWATCH_KIND, e))?;
    // The watched roots: each configured path resolved against the service root.
    let roots: Vec<PathBuf> = cfg.paths.iter().map(|p| ctx.root.join(p)).collect();
    // Anchor the glob/ignore filter at the same resolved roots the adapter watches,
    // so `glob` is relative to each `paths` entry (ADR-0016 §7). `roots` is moved
    // into the adapter below, so clone it for the filter.
    let filter = WatchFilter::new(
        cfg.events.iter().copied().map(event_kind).collect(),
        cfg.glob,
        cfg.ignore,
        roots.clone(),
    );
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    let trigger = WatchTrigger::new(
        Box::new(LazyFsWatch::new(roots)),
        filter,
        cfg.debounce,
        Arc::new(SystemClock::new()),
        base,
    );
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: false,
        manual: false,
        provides_claim: false,
        warnings: Vec::new(),
    })
}

/// The built-in `manual` trigger's factory: a service with **no native trigger source** —
/// it runs **only** on the operator's `t` key (no schedule, no poll). It takes no
/// settings, so validation is the trivial reject-unknown seam ([`manual_config`], an unknown
/// key ⇒ `InvalidSetting`); the [`ManualTrigger`] rides its own [`RunGate`] the supervisor's
/// `Run` routes into. Like the interval trigger it prepares no scratch and raises no
/// warnings.
fn manual_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    manual_config(settings).map_err(|e| invalid_setting(MANUAL_KIND, e))?;
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    Ok(BuiltTrigger {
        trigger: Arc::new(ManualTrigger::new(base)),
        prepares_scratch: false,
        // The one `true`: the on-demand `t` naming signal (ADR-0050 §6a).
        manual: true,
        provides_claim: false,
        warnings: Vec::new(),
    })
}

/// The default loopback address the shared webhook server binds when a `webhook` trigger
/// names no `listen` (ADR-0055). This is only the default: a custom `listen` binds its
/// `host:port` as-is, so TLS and public exposure remain the operator's reverse proxy.
const DEFAULT_WEBHOOK_LISTEN: &str = "127.0.0.1:8787";

/// Process-wide shared webhook servers, keyed by bind address (ADR-0055). Every `webhook`
/// trigger on the same address shares **one** bound port (routed by id), and a cold
/// reload reuses the already-bound server rather than rebinding it — so removed triggers
/// just drop their registration (RAII-unregister) and new ones register against the
/// retained server. A reload registers every id it rebuilds, including ids that are
/// already live (this build runs before the reconcile decides which builds to keep), so
/// the registry refcounts each id rather than replacing it (see `Route` there). Created
/// lazily and **socket-free** (the bind is deferred to first
/// arm, reached only under the supervisor's drive loop); entries live for the process, so
/// the OS reclaims the port at exit.
fn webhook_registries() -> &'static Mutex<HashMap<SocketAddr, Arc<WebhookRegistry>>> {
    static REGISTRIES: OnceLock<Mutex<HashMap<SocketAddr, Arc<WebhookRegistry>>>> = OnceLock::new();
    REGISTRIES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The shared [`WebhookRegistry`] for `addr`, created (socket-free) on first request and
/// reused thereafter — so services on the same address share one server and a reload
/// rebinds nothing. An arm failure needs no sink here: a bind that fails, like an endpoint
/// that later dies, faults the services that depend on it, so the diagnostic is the
/// supervisor's `crashed` reason.
fn shared_webhook_registry(addr: SocketAddr) -> Arc<WebhookRegistry> {
    let mut map = webhook_registries()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    Arc::clone(
        map.entry(addr)
            .or_insert_with(|| WebhookRegistry::new(addr)),
    )
}

/// A [`WebhookSource`] that never runs — it blocks until `stop`, then drains. Used on
/// the hermetic `validate`/`doctor` build (where `ctx.webhook_bind` is `false`), so the
/// webhook trigger constructs to read its warnings without ever binding a socket
/// (ADR-0010 hermeticity), mirroring the `run_log: None` no-op split.
struct DetachedWebhookSource;

impl WebhookSource for DetachedWebhookSource {
    fn next_delivery(&self, stop: &StopToken) -> DeliveryOutcome {
        while !stop.is_stopped() {
            stop.wait_timeout(Duration::from_millis(50));
        }
        DeliveryOutcome::Interrupted
    }
}

/// The built-in `webhook` doorbell trigger's factory (ADR-0055): validate the `id`/`listen`
/// settings, resolve the bind address (default `127.0.0.1:8787`, a bad `host:port` is an
/// `InvalidSetting` caught at `validate` too), and assemble a [`WebhookTrigger`].
///
/// On the run path (`ctx.webhook_bind`), the trigger registers its secret `id` against the
/// shared server for its address (one per address, reused across reloads) — the capability
/// URL, where the `id` **is** the secret. On the hermetic `validate`/`doctor` build it uses
/// a [`DetachedWebhookSource`] that never binds a socket. A short-but-non-empty `id` earns a
/// non-fatal [`ConfigWarning::WeakWebhookId`] built **here** (where the service name is known
/// via `ctx.service_name`), with an empty `file` stamped at the `collect_wiring_errors` seam,
/// exactly as the `monthly` overshoot is.
fn webhook_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = webhook_config(settings).map_err(|e| invalid_setting(WEBHOOK_KIND, e))?;
    // Resolve the bind address (validated on every path, so a bad address faults at
    // `validate`/`doctor`, not just at run). Default loopback when `listen` is omitted.
    let listen = cfg.listen.as_deref().unwrap_or(DEFAULT_WEBHOOK_LISTEN);
    let addr: SocketAddr = listen.parse().map_err(|_| ConfigError::InvalidSetting {
        kind: WEBHOOK_KIND.to_string(),
        key: "listen".to_string(),
        line: cfg.listen_line,
        problem: format!("`{listen}` is not a valid `host:port` address"),
    })?;
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    // On the run path, register the secret id against the shared server for this address
    // (one per address, reused across reloads); on the hermetic build, a detached source
    // that never binds a socket and drains on stop.
    let source: Box<dyn WebhookSource + Send + Sync> = if ctx.webhook_bind {
        shared_webhook_registry(addr).register(&cfg.id)
    } else {
        Box::new(DetachedWebhookSource)
    };
    let mut warnings = Vec::new();
    if cfg.is_weak_id() {
        warnings.push(ConfigWarning::WeakWebhookId {
            service: ctx.service_name.clone(),
            id_len: cfg.id.chars().count(),
            line: cfg.id_line,
            file: PathBuf::new(),
        });
    }
    Ok(BuiltTrigger {
        trigger: Arc::new(WebhookTrigger::new(source, base)),
        prepares_scratch: false,
        manual: false,
        provides_claim: false,
        warnings,
    })
}

/// Lower the config layer's [`EventKindToken`] to the engine's [`EventKind`] — the
/// one place the two coarse event vocabularies meet (both `create`/`modify`/`delete`).
fn event_kind(token: EventKindToken) -> EventKind {
    match token {
        EventKindToken::Create => EventKind::Create,
        EventKindToken::Modify => EventKind::Modify,
        EventKindToken::Delete => EventKind::Delete,
    }
}

/// Lower the config layer's Monday-first `0..=6` weekday ordinals to the engine's
/// [`Weekday`]. The config validated the range, so an out-of-range ordinal cannot
/// arise; it is mapped defensively to Monday rather than panicking.
fn days_to_weekdays(days: &[u8]) -> Vec<Weekday> {
    days.iter()
        .map(|&d| match d {
            0 => Weekday::Mon,
            1 => Weekday::Tue,
            2 => Weekday::Wed,
            3 => Weekday::Thu,
            4 => Weekday::Fri,
            5 => Weekday::Sat,
            6 => Weekday::Sun,
            _ => Weekday::Mon,
        })
        .collect()
}

/// Lower the config layer's [`OrdinalDayToken`]s to the engine's [`OrdinalDay`]s — the
/// `monthly` `<ordinal>-<weekday>` seam (ADR-0054, ADR-0078), a sibling of
/// [`days_to_weekdays`] which it reuses for the named half.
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

/// The **process** string a claim is posted as — this daemon's pid, so it changes on
/// every restart (a plugin trigger's `hello` hands it to its plugin as `owner`).
pub(crate) fn claim_owner() -> String {
    format!("afkd-{}", std::process::id())
}

/// The **configured** service a parked item is handed back to: `service_name` with its
/// instance suffix stripped, so a pool copy and its base are one park owner (ADR-0047
/// decision #8).
pub(crate) fn park_service(service_name: &str) -> &str {
    instance_base(service_name).unwrap_or(service_name)
}

/// Map a provider's [`SettingsError`] into the user-facing
/// [`ConfigError::InvalidSetting`], tagging it with the provider `kind`.
fn invalid_setting(kind: &str, err: SettingsError) -> ConfigError {
    ConfigError::InvalidSetting {
        kind: kind.to_string(),
        key: err.key,
        line: err.line,
        problem: err.problem,
    }
}

/// The keys a proto 2 worker kind's agent sends its plugin: the manifest's own, less any
/// afkd's common agent keys shadow (§9.1) — `timeout`, `skills` and `session` are afkd's,
/// and never cross. `None` for a proto 1 kind, whose block is a vocabulary rather than
/// typed values.
fn v2_agent_schema(decl: &PluginKind) -> Option<afkd_lang::schema::Schema> {
    let kind = decl.schema.as_ref()?.workers.get(&decl.kind)?;
    let afkd = afkd_lang::schema::worker_common();
    Some(afkd_lang::schema::Schema::new(
        kind.settings
            .keys
            .iter()
            .filter(|key| afkd.key(&key.name).is_none())
            .cloned()
            .collect(),
    ))
}

/// Build the worker router: group the agents by kind, validate+construct each
/// kind's provider, and dispatch by kind. An unknown kind is a configuration
/// error.
///
/// Returns the router **paired with the de-duplicated host requirements** every
/// routed provider declared (ADR-0014 §7): each factory yields its concrete
/// worker's standalone [`DeclaresHostNeeds`](afkd_engine::readiness::DeclaresHostNeeds)
/// declaration as data (the worker is shared by every service, so its requirements
/// are config-wide). Iterated in sorted-kind order for a deterministic probe
/// order; a provider with no host need contributes nothing.
///
/// The third element accumulates the non-fatal [`ConfigWarning`]s the providers'
/// settings raised (today an unrecognized `model`) across kinds, for the caller to
/// stamp + surface.
pub(crate) fn build_worker_router(
    providers: &ProviderRegistry,
    agents: &[Agent],
    process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltRouter, ConfigError> {
    let mut groups: BTreeMap<String, Vec<&Agent>> = BTreeMap::new();
    for agent in agents {
        groups
            .entry(agent.worker_kind.clone())
            .or_default()
            .push(agent);
    }
    let mut workers: HashMap<String, Box<dyn Worker + Send + Sync>> = HashMap::new();
    // `groups` is a BTreeMap, so this iterates kinds in sorted order — a stable,
    // deterministic probe order without the wiring naming any provider.
    let mut requirements: Vec<HostRequirement> = Vec::new();
    // Each provider's non-fatal settings warnings (today an unrecognized `model`),
    // accumulated across kinds and bubbled to the caller (which stamps + surfaces them).
    let mut warnings: Vec<ConfigWarning> = Vec::new();
    for (kind, group) in groups {
        let provision = providers
            .worker(&kind)
            .ok_or_else(|| ConfigError::UnknownKind {
                role: "worker".to_string(),
                suggestion: afkd_config::nearest_keyword(&kind, &providers.worker_kinds()),
                kind: kind.clone(),
                line: group.first().map_or(0, |a| a.line),
            })?;
        let (worker, reqs, warns): (Box<dyn Worker + Send + Sync>, _, _) = match provision {
            WorkerProvision::Builtin(factory) => factory(&group, process_groups)?,
            // A plugin-provided kind: every agent's settings are validated against the
            // manifest (the same fault shape a built-in raises) and then **lowered** for
            // the wire, so a declared vocabulary the operator wrote reaches the plugin
            // rather than being validated and discarded. A proto 2 kind's block was typed
            // by the checker instead, so it is lowered from those typed values as a v2
            // companion's file is. The manifest's own host requirements join the
            // config-wide list exactly as a factory's do — read as declared data, never
            // asked of a running plugin. It raises no warnings: a manifest declares a
            // vocabulary, not a model catalogue.
            WorkerProvision::Plugin(decl) => {
                let own = v2_agent_schema(decl);
                let mut settings = BTreeMap::new();
                for agent in &group {
                    let json = match &own {
                        Some(own) => typed_settings(Some(own), &agent.plugin_settings),
                        None => {
                            validate_plugin_settings(decl, &agent.settings, &kind)?;
                            pluginworker::settings_json(decl, &agent.settings)
                        }
                    };
                    settings.insert(agent.name.clone(), json);
                }
                (
                    Box::new(PluginWorker::new(
                        decl,
                        settings,
                        Arc::clone(process_groups),
                    )),
                    decl.requires.clone(),
                    Vec::new(),
                )
            }
        };
        for req in reqs {
            if !requirements.contains(&req) {
                requirements.push(req);
            }
        }
        warnings.extend(warns);
        workers.insert(kind, worker);
    }
    Ok((Arc::new(WorkerRouter { workers }), requirements, warnings))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use afkd_config::Companion;
    use afkd_lang::ir::SettingValue;

    use super::*;

    /// A minimal agent naming `worker_kind` with empty (all-optional) settings — enough
    /// to drive the wiring/routing arms without a live worker.
    fn agent(name: &str, worker_kind: &str, line: usize) -> Agent {
        Agent {
            name: name.to_string(),
            namespace: String::new(),
            line,
            worker_kind: worker_kind.to_string(),
            timeout: Duration::from_secs(1),
            skills: Vec::new(),
            settings: SettingsTree::default(),
            plugin_settings: Vec::new(),
        }
    }

    /// The compiled-in registry is exactly the vendor-blind kinds and the two workers: an
    /// issue tracker is an installed plugin (ADR-0082), never a factory compiled in here.
    #[test]
    fn the_builtin_registry_carries_only_the_vendor_blind_kinds() {
        let providers = ProviderRegistry::builtin();
        assert_eq!(
            providers.trigger_kinds(),
            ["daily", "fswatch", "hourly", "interval", "manual", "monthly", "webhook"]
        );
        assert_eq!(providers.worker_kinds(), ["claude", "codex"]);
    }

    /// **No silent widening.** The duration-key tables and the registry are two lists of the
    /// same kinds, so a vendor registered without answering "which of your keys is a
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
        assert!(BuiltinSchema.trigger_duration_keys(MANUAL_KIND).is_empty());
        assert!(BuiltinSchema
            .trigger_duration_keys("no-such-kind")
            .is_empty());
        assert!(BuiltinSchema
            .worker_duration_keys("no-such-kind")
            .is_empty());
        // An agent's `worker_kind` is empty until `resolved_agents` defaults it, so the
        // schema resolves the default itself rather than miss the row.
        assert_eq!(
            BuiltinSchema.worker_duration_keys(""),
            BuiltinSchema.worker_duration_keys(crate::DEFAULT_WORKER_KIND)
        );
    }

    /// A registry over a tempdir holding one `provider` (`linear`), one `companion`
    /// (`webui`) declaring a realistic vocabulary, and one `conf-pack` (`notes`) — the
    /// three shapes a `plugin` block can name, so each refusal is asserted against a real
    /// manifest rather than a hand-built record.
    fn registry_with_three_shapes(root: &std::path::Path) -> ProviderRegistry {
        let plant = |dir: &str, body: &str| {
            let home = root.join(dir);
            std::fs::create_dir_all(&home).expect("plugin dir");
            std::fs::write(home.join("afkd-plugin.toml"), body).expect("manifest");
        };
        plant(
            "linear",
            "name = \"linear\"\nversion = \"0.3.1\"\nproto = 1\nshape = \"provider\"\n\
             source = \"https://github.com/example/afkd-linear\"\nexec = \"afkd-linear\"\n\
             \n[[trigger]]\nkind = \"linear\"\nsettings = [\"api_key\"]\n",
        );
        plant(
            "webui",
            "name = \"webui\"\nversion = \"0.1.0\"\nproto = 1\nshape = \"companion\"\n\
             source = \"https://github.com/example/afkd-webui\"\nexec = \"webui\"\n\
             \n[config]\nsettings = [\"port\", \"log_lines\", \"refresh\", \"allow\"]\n\
             required = [\"port\"]\nrepeatable = [\"allow\"]\ndurations = [\"refresh\"]\n",
        );
        plant(
            "notes",
            "name = \"notes\"\nversion = \"1.2.0\"\nproto = 1\nshape = \"conf-pack\"\n\
             source = \"https://github.com/example/afkd-notes\"\n",
        );
        let (plugins, faults) = ProviderRegistry::load_plugins_from(root);
        assert!(faults.is_empty(), "{faults:?}");
        ProviderRegistry::with_plugins(plugins)
    }

    // Load one in-memory config — the shape the two validation seams are handed. On v1:
    // every config these tests load is a v1 `plugin` block, a `run_plugin` step or a
    // proto-1 kind, none of which a v2 config can spell.
    use crate::testconfig::v1::load_src;

    /// The four ways a `plugin` block goes wrong, each carrying the structured fields the
    /// surfaces render — and all four **accumulating**, so four bad blocks card as four.
    #[test]
    fn every_bad_plugin_block_is_named_and_they_accumulate() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry_with_three_shapes(tmp.path());
        let config = load_src(
            "plugin nosuch { }\n\
             plugin wbeui { }\n\
             plugin linear { api_key \"k\" }\n\
             plugin notes { }\n\
             plugin webui { port 8770; prot 8771 }\n\
             plugin @testplugs/webui { }\n",
        );
        let errors = validate_plugin_blocks(&providers, &config);
        assert_eq!(
            errors.len(),
            6,
            "every block faults independently: {errors:?}"
        );

        // 1. Nothing of that name is installed, and nothing is close enough to suggest.
        match &errors[0] {
            ConfigError::UnknownPlugin {
                name,
                line,
                suggestion,
            } => {
                assert_eq!(name, "nosuch");
                assert_eq!(*line, 1);
                assert_eq!(suggestion.as_deref(), None);
            }
            other => panic!("expected UnknownPlugin, got {other:?}"),
        }
        // 2. …and a near miss carries the nearest **installed** name.
        match &errors[1] {
            ConfigError::UnknownPlugin {
                name, suggestion, ..
            } => {
                assert_eq!(name, "wbeui");
                assert_eq!(suggestion.as_deref(), Some("webui"));
            }
            other => panic!("expected UnknownPlugin, got {other:?}"),
        }
        // 3-4. Installed, but not the shape a `plugin` block configures — each naming the
        //      shape it actually is, so the message says where its settings really go.
        for (at, name, shape, line) in [(2, "linear", "provider", 3), (3, "notes", "conf-pack", 4)]
        {
            match &errors[at] {
                ConfigError::PluginNotCompanion {
                    name: got,
                    shape: got_shape,
                    line: got_line,
                } => {
                    assert_eq!(
                        (got.as_str(), got_shape.as_str(), *got_line),
                        (name, shape, line)
                    );
                }
                other => panic!("expected PluginNotCompanion for {name}, got {other:?}"),
            }
        }
        // 5. A key the manifest never declared — `validate_plugin_settings` verbatim, so
        //    the fault is tagged with the **plugin's name** and carries the nearest hint.
        match &errors[4] {
            ConfigError::InvalidSetting {
                kind,
                key,
                line,
                problem,
            } => {
                assert_eq!(kind, "webui");
                assert_eq!(key, "prot");
                assert_eq!(*line, 5);
                assert!(problem.contains("did you mean `port`"), "{problem}");
            }
            other => panic!("expected InvalidSetting, got {other:?}"),
        }
        // 6. A scoped name reaches here as that exact string rather than being lexed
        //    apart — what discovery needs from the grammar to resolve `@scope/leaf`.
        match &errors[5] {
            ConfigError::UnknownPlugin { name, .. } => assert_eq!(name, "@testplugs/webui"),
            other => panic!("expected UnknownPlugin, got {other:?}"),
        }
    }

    /// A missing **required** key points at the block's own opening brace, and a block
    /// that satisfies the manifest raises nothing — including the empty block a companion
    /// with no `[config]` table takes.
    #[test]
    fn a_well_formed_plugin_block_is_clean_and_a_missing_required_key_is_not() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry_with_three_shapes(tmp.path());

        // A rich, legal block: every declared key, the repeatable one twice, a duration
        // spelled as a duration, and a wide-glyph value.
        let config = load_src(
            "plugin webui {\n  port 8770\n  log_lines 500\n  refresh 1m\n\
             \n  allow \"10.0.0.1\"\n  allow \"::1\"\n}\n",
        );
        assert!(
            validate_plugin_blocks(&providers, &config).is_empty(),
            "{:?}",
            validate_plugin_blocks(&providers, &config)
        );

        // A block missing `port` faults at the block's opening brace, not at line 0.
        let config = load_src(
            "service s { trigger none; run { run_cmd \"true\" } }\n\
                               plugin webui {\n  log_lines 500\n}\n",
        );
        match validate_plugin_blocks(&providers, &config).as_slice() {
            [ConfigError::InvalidSetting {
                kind, key, line, ..
            }] => {
                assert_eq!((kind.as_str(), key.as_str()), ("webui", "port"));
                assert_eq!(*line, 2, "the block's own opening brace");
            }
            other => panic!("expected one missing-required fault, got {other:?}"),
        }

        // A config naming no plugin at all is clean, so the pass is not raising a fault
        // per *installed* plugin.
        let config = load_src("service s { trigger none; run { run_cmd \"true\" } }\n");
        assert!(validate_plugin_blocks(&providers, &config).is_empty());
    }

    /// The registry [`registry_with_three_shapes`] builds, with `linear` widened to declare
    /// the two command verbs the `run_plugin` tests invoke — one taking a bag with a nested
    /// block, one bare.
    ///
    /// A separate planter rather than widening the shared one: every `plugin`-block test
    /// above asserts a **count** of faults over that registry, and a new declaration there
    /// would be a silent change to what those counts mean.
    fn registry_with_commands(root: &std::path::Path) -> ProviderRegistry {
        let home = root.join("linear");
        std::fs::create_dir_all(&home).expect("plugin dir");
        std::fs::write(
            home.join("afkd-plugin.toml"),
            "name = \"linear\"\nversion = \"0.3.1\"\nproto = 1\nshape = \"provider\"\n\
             source = \"https://github.com/example/afkd-linear\"\nexec = \"afkd-linear\"\n\
             \n[[trigger]]\nkind = \"linear\"\nsettings = [\"api_key\"]\n\
             \n[[command]]\nverb = \"comment\"\nsettings = [\"text\", \"label\", \"move_to\"]\n\
             required = [\"text\"]\nrepeatable = [\"label\"]\n\
             \n[[command.block]]\npath = \"move_to\"\nsettings = [\"at\"]\n\
             \n[[command]]\nverb = \"is_stale\"\n",
        )
        .expect("manifest");
        // A companion beside it, so the shape refusal is asserted against a real manifest.
        let webui = root.join("webui");
        std::fs::create_dir_all(&webui).expect("plugin dir");
        std::fs::write(
            webui.join("afkd-plugin.toml"),
            "name = \"webui\"\nversion = \"0.1.0\"\nproto = 1\nshape = \"companion\"\n\
             source = \"https://github.com/example/afkd-webui\"\nexec = \"webui\"\n",
        )
        .expect("manifest");
        let (plugins, faults) = ProviderRegistry::load_plugins_from(root);
        assert!(faults.is_empty(), "{faults:?}");
        ProviderRegistry::with_plugins(plugins)
    }

    /// An uninstalled plugin, an unknown verb, and a plugin of the wrong shape are
    /// each a **load** fault with the right suggestion — and they accumulate.
    ///
    /// Every leg is reached through a different part of the config, which is also the walk's
    /// own coverage: a service `run` body, a nested `in_sandbox`, an `if`'s guard, its
    /// `else` branch, and a top-level `workflow`.
    #[test]
    fn every_unresolvable_run_plugin_is_named_and_they_accumulate() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry_with_commands(tmp.path());
        let config = load_src(
            "sandbox box { network none }\n\
             workflow w {\n\
             \x20 run_plugin linerr comment { text \"t\" }\n\
             }\n\
             service s {\n\
             \x20 trigger none\n\
             \x20 run {\n\
             \x20   run_plugin linear commnt { text \"t\" }\n\
             \x20   in_sandbox box { run_plugin webui comment { text \"t\" } }\n\
             \x20   if run_plugin linear is_stal { break } else { \
             run_plugin @scope/媒体 記録 }\n\
             \x20 }\n\
             }\n",
        );
        let errors = validate_plugin_commands(&providers, &config);
        assert_eq!(
            errors.len(),
            5,
            "every step faults independently: {errors:?}"
        );

        // 1. The workflow body, walked in its own right: a near-miss name carries the
        //    nearest **installed** plugin, and the fault points at the step's own line.
        match &errors[0] {
            ConfigError::UnknownPlugin {
                name,
                line,
                suggestion,
            } => {
                assert_eq!((name.as_str(), *line), ("linerr", 3));
                assert_eq!(suggestion.as_deref(), Some("linear"));
            }
            other => panic!("expected UnknownPlugin, got {other:?}"),
        }
        // 2. An installed plugin, a verb it does not declare: the hint is drawn from
        //    **that plugin's** verbs, never from another's.
        match &errors[1] {
            ConfigError::UnknownPluginCommand {
                plugin,
                verb,
                line,
                suggestion,
            } => {
                assert_eq!(
                    (plugin.as_str(), verb.as_str(), *line),
                    ("linear", "commnt", 8)
                );
                assert_eq!(suggestion.as_deref(), Some("comment"));
            }
            other => panic!("expected UnknownPluginCommand, got {other:?}"),
        }
        // 3. Inside an `in_sandbox` body — installed, but a companion, so the refusal is
        //    about the **shape** and not about a verb that could never exist.
        match &errors[2] {
            ConfigError::NotACommandProvider { name, shape, line } => {
                assert_eq!(
                    (name.as_str(), shape.as_str(), *line),
                    ("webui", "companion", 9)
                );
            }
            other => panic!("expected NotACommandProvider, got {other:?}"),
        }
        // 4. A **guard leaf** is resolved exactly as a statement is.
        match &errors[3] {
            ConfigError::UnknownPluginCommand {
                verb, suggestion, ..
            } => {
                assert_eq!(verb, "is_stal");
                assert_eq!(suggestion.as_deref(), Some("is_stale"));
            }
            other => panic!("expected UnknownPluginCommand, got {other:?}"),
        }
        // 5. …and the `else` branch, over a scoped wide-glyph name that reaches here as
        //    that exact string rather than being lexed apart.
        match &errors[4] {
            ConfigError::UnknownPlugin { name, .. } => assert_eq!(name, "@scope/媒体"),
            other => panic!("expected UnknownPlugin, got {other:?}"),
        }
    }

    /// A bag key the verb does not declare faults at **its own** line, a missing
    /// `required` key at the **bag's opening brace**, and a nested block under a key with
    /// no `[[command.block]]` is refused — the predecessor's rule, re-asserted through
    /// this new declaration site.
    #[test]
    fn a_run_plugin_bag_is_judged_by_the_verbs_own_vocabulary() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry_with_commands(tmp.path());

        // An undeclared key, four lines into the bag: the fault is that key's line.
        let config = load_src(
            "workflow w {\n\
             \x20 run_plugin linear comment {\n\
             \x20   text \"t\"\n\
             \x20   labl \"x\"\n\
             \x20 }\n\
             }\n",
        );
        match validate_plugin_commands(&providers, &config).as_slice() {
            [ConfigError::InvalidSetting {
                kind,
                key,
                line,
                problem,
            }] => {
                // The kind is `<plugin> <verb>`, so the message says which of a plugin's
                // verbs the key was mis-spelled on.
                assert_eq!(kind, "linear comment");
                assert_eq!(key, "labl");
                assert_eq!(*line, 4, "the offending key's own line");
                assert!(problem.contains("did you mean `label`"), "{problem}");
            }
            other => panic!("expected one undeclared-key fault, got {other:?}"),
        }

        // A bag omitting `text` faults at the bag's own opening brace, not at line 0 and
        // not at the step's line — the two differ here, so the assertion is not vacuous.
        let config = load_src(
            "workflow w {\n\
             \x20 run_plugin linear comment { label \"x\" }\n\
             }\n",
        );
        match validate_plugin_commands(&providers, &config).as_slice() {
            [ConfigError::InvalidSetting { key, line, .. }] => {
                assert_eq!(key, "text");
                assert_eq!(*line, 2);
            }
            other => panic!("expected one missing-required fault, got {other:?}"),
        }

        // A nested block under a key with no `[[command.block]]` of its own.
        let config = load_src(
            "workflow w {\n\
             \x20 run_plugin linear comment { text \"t\" { deep 1 } }\n\
             }\n",
        );
        match validate_plugin_commands(&providers, &config).as_slice() {
            [ConfigError::InvalidSetting { key, problem, .. }] => {
                assert_eq!(key, "text");
                assert!(problem.contains("takes no block"), "{problem}");
            }
            other => panic!("expected one nested-block fault, got {other:?}"),
        }

        // …and the legal shape raises nothing: the required key, the repeatable one twice,
        // a declared nested block, a wide-glyph value and a run reference.
        let config = load_src(
            "workflow w {\n\
             \x20 run_plugin linear comment {\n\
             \x20   text \"handled 媒体 in @{run:name}\"\n\
             \x20   label triaged\n\
             \x20   label 媒体\n\
             \x20   move_to \"Done\" { at top }\n\
             \x20 }\n\
             \x20 run_plugin linear is_stale\n\
             }\n",
        );
        assert!(
            validate_plugin_commands(&providers, &config).is_empty(),
            "{:?}",
            validate_plugin_commands(&providers, &config)
        );

        // A config naming no plugin command at all is clean, so the pass is not raising a
        // fault per *installed* verb.
        let config = load_src("service s { trigger none; run { run_cmd \"true\" } }\n");
        assert!(validate_plugin_commands(&providers, &config).is_empty());
    }

    /// `companion_specs` lowers a `plugin` block the way the child will read it — and
    /// canonicalizes **only** the keys the manifest declared as durations.
    ///
    /// The block is deliberately rich rather than a one-key placeholder: a repeatable key at
    /// count 2, a nested block, a duration, a unicode/wide scalar, and a bare flag — the
    /// shapes `settings_json`'s table maps, so a lowering regression shows up here and not
    /// only in an e2e.
    #[test]
    fn companion_specs_lowers_the_block_and_canonicalizes_only_declared_durations() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("webui").join("bin")).expect("plugin dir");
        std::fs::write(
            root.join("webui").join("afkd-plugin.toml"),
            "name = \"webui\"\nversion = \"0.1.0\"\nproto = 1\nshape = \"companion\"\n\
             source = \"/srv/webui\"\nexec = \"bin/webui\"\n\
             \n[config]\nsettings = [\"port\", \"refresh\", \"stale\", \"allow\", \
             \"title\", \"verbose\", \"tls\"]\nrequired = [\"port\"]\n\
             repeatable = [\"allow\"]\ndurations = [\"refresh\"]\n\
             \n[[config.block]]\npath = \"tls\"\nsettings = [\"cert\"]\n",
        )
        .expect("manifest");
        let (plugins, faults) = ProviderRegistry::load_plugins_from(root);
        assert!(faults.is_empty(), "{faults:?}");
        let providers = ProviderRegistry::with_plugins(plugins);

        let config = load_src(
            "plugin webui {\n  port 8770\n  refresh 1m\n  stale 1m\n\
             \n  allow \"10.0.0.1\"\n  allow \"::1\"\n\
             \n  title \"監視サービス — afkd\"\n  verbose\n\
             \n  tls \"on\" { cert \"/etc/x.pem\" }\n}\n",
        );
        let specs = companion_specs(&providers, &config);
        assert_eq!(specs.len(), 1, "one block, one companion: {specs:?}");
        let spec = &specs[0];
        assert_eq!(spec.name, "webui");
        assert_eq!(
            spec.exec,
            root.join("webui").join("bin").join("webui"),
            "`exec` is joined onto the plugin's own directory"
        );
        assert_eq!(
            spec.dir,
            root.join("webui"),
            "the child's working directory is the plugin directory, not `exec`'s parent"
        );
        assert_eq!(
            spec.settings,
            serde_json::json!({
                "port": "8770",
                // Declared a duration: canonicalized, so `1m` and `60s` lower alike.
                "refresh": "60000ms",
                // A duration *value* on a key the manifest did not declare crosses exactly
                // as written — the plugin owns the meaning of its own keys.
                "stale": "1m",
                // Repeatable: an array at any count.
                "allow": ["10.0.0.1", "::1"],
                "title": "監視サービス — afkd",
                "verbose": true,
                "tls": {"@value": "on", "cert": "/etc/x.pem"},
            }),
        );

        // The same block with the duration respelled lowers to the **same** spec, which is
        // what makes the reload's by-value comparison refuse to bounce the child.
        let respelled = load_src(
            "plugin webui {\n  port 8770\n  refresh 60s\n  stale 1m\n\
             \n  allow \"10.0.0.1\"\n  allow \"::1\"\n\
             \n  title \"監視サービス — afkd\"\n  verbose\n\
             \n  tls \"on\" { cert \"/etc/x.pem\" }\n}\n",
        );
        assert_eq!(
            companion_specs(&providers, &respelled),
            specs,
            "`1m` and `60s` are the same companion"
        );

        // A repeatable key written **once** is still an array: a plugin reading `allow`
        // must not get a string when the operator wrote one and an array when they wrote two.
        let single = load_src("plugin webui {\n  port 8770\n  allow \"10.0.0.1\"\n}\n");
        assert_eq!(
            companion_specs(&providers, &single)[0].settings,
            serde_json::json!({"port": "8770", "allow": ["10.0.0.1"]}),
        );

        // And a config naming no plugin resolves to no companions — the negative control
        // that keeps the daemon from spawning anything merely because it is installed.
        let none = load_src("service s { trigger none; run { run_cmd \"true\" } }\n");
        assert!(companion_specs(&providers, &none).is_empty());
    }

    /// A `plugin` block naming a shape that is not a companion, or a name nothing installed
    /// answers to, resolves to **no** spec rather than panicking: `validate_plugin_blocks`
    /// already refused that config on both the boot and the reload path, and this function
    /// has to stay total.
    #[test]
    fn companion_specs_skips_a_block_no_companion_answers() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry_with_three_shapes(tmp.path());
        let config = load_src(
            "plugin linear { api_key \"k\" }\nplugin notes { }\nplugin nosuch { }\n\
             plugin webui { port 8770 }\n",
        );
        let specs = companion_specs(&providers, &config);
        assert_eq!(
            specs.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["webui"],
            "a provider, a conf pack and an unknown name each contribute nothing"
        );
    }

    /// A v2 config's companion, `install` with the file values `settings`.
    fn v2_companion(install: &str, settings: &[(&str, SettingValue)]) -> Companion {
        Companion {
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
             [[config.setting]]\nname = \"allow\"\ntype = \"list[string]\"\n\
             [[config.setting]]\nname = \"limits\"\ntype = \"map[int]\"\n\
             [[config.setting]]\nname = \"title\"\ntype = \"string\"\n\
             [[config.setting]]\nname = \"theme\"\ntype = \"enum\"\n\
             values = [\"dark\", \"light\"]\ndefault = \"dark\"\n\
             [[config.setting]]\nname = \"verbose\"\ntype = \"bool\"\n",
        );
        // A proto 2 companion declaring no `[config]`: it runs, and is told nothing.
        plant(
            "@acme/bare",
            "name = \"@acme/bare\"\nversion = \"0.1.0\"\nproto = 2\nshape = \"companion\"\n\
             source = \"/srv/bare\"\nexec = \"bare\"\n",
        );
        let (plugins, faults) = ProviderRegistry::load_plugins_from(root);
        assert!(faults.is_empty(), "{faults:?}");
        let providers = ProviderRegistry::with_plugins(plugins);

        let text = |t: &str| Value::Str(t.into());
        let written = |refresh: i64| {
            v2_companion(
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
                    ("theme", SettingValue::Word("light".into())),
                    ("verbose", SettingValue::Value(Value::Bool(true))),
                ],
            )
        };
        let config = Config {
            companions: vec![v2_companion("@acme/bare", &[]), written(60_000)],
            ..Config::default()
        };
        let specs = companion_specs(&providers, &config);
        let [bare, webui] = specs.as_slice() else {
            panic!("two companions: {specs:?}");
        };
        assert_eq!(bare.name, "@acme/bare");
        assert_eq!(bare.settings, serde_json::json!({}));
        assert_eq!(webui.name, "@acme/webui");
        assert_eq!(webui.proto, plugins::PROTO_V2);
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
                "theme": "light",
                "verbose": true,
            }),
        );

        // With no file at all: the defaults, and a key with none is left out.
        let fileless = Config {
            companions: vec![v2_companion("@acme/webui", &[])],
            ..Config::default()
        };
        assert_eq!(
            companion_specs(&providers, &fileless)[0].settings,
            serde_json::json!({"port": 8770, "refresh": 30000, "theme": "dark"}),
        );

        // `refresh 1m` and `refresh 60s` both reach here as 60 000 ms (lowered by value), so
        // only a changed value is a different spec — the reload's whole diff.
        let changed = Config {
            companions: vec![v2_companion("@acme/bare", &[]), written(90_000)],
            ..Config::default()
        };
        assert_eq!(
            companion_specs(&providers, &config),
            specs,
            "the fold is a pure function of the config"
        );
        assert_ne!(companion_specs(&providers, &changed), specs);

        // A v1 block and a v2 companion in one config both come back, the block first.
        let both = Config {
            plugins: load_src("plugin @acme/webui { port 8771 }\n").plugins,
            companions: vec![v2_companion("@acme/bare", &[])],
            ..Config::default()
        };
        let names: Vec<String> = companion_specs(&providers, &both)
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["@acme/webui", "@acme/bare"]);
    }

    /// A companion placed flat, `plugins/webui/`, is `webui` to the registry but
    /// `@local/webui` to a v2 config, which names it through `lang_installed`. The v2 fold
    /// resolves it by that install name, so it starts rather than being silently skipped.
    #[test]
    fn a_flat_directory_companion_starts_under_its_local_name() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry_with_three_shapes(tmp.path());
        assert!(
            providers.installed_plugin("@local/webui").is_none(),
            "the v1 lookup is by directory name"
        );
        let config = Config {
            companions: vec![v2_companion("@local/webui", &[])],
            ..Config::default()
        };
        let specs = companion_specs(&providers, &config);
        let [spec] = specs.as_slice() else {
            panic!("one companion: {specs:?}");
        };
        assert_eq!(spec.name, "@local/webui");
        assert_eq!(spec.dir, tmp.path().join("webui"));
        assert_eq!(spec.proto, plugins::PROTO_V1);
        assert_eq!(spec.settings, serde_json::json!({}));
    }

    /// A companion's block and a provider's `trigger` block are validated by the **same**
    /// function, so an unknown key in either reads identically — the parity the two
    /// surfaces must not drift apart on.
    ///
    /// Asserted through the shared helper's own output over one vocabulary, rather than
    /// two hand-written expected strings: the two faults are compared field by field after
    /// masking only the tag (a kind's word vs. a plugin's name) and the line.
    #[test]
    fn a_companion_blocks_unknown_key_reads_exactly_like_a_triggers() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        // **One** vocabulary, declared twice — once as a trigger kind, once as a
        // companion's `[config]` — so the two paths are judged against the same names and
        // any difference in the fault is the code's, not the fixture's.
        let vocab = "settings = [\"port\", \"log_lines\", \"refresh\", \"allow\"]\n\
                     required = [\"port\"]\nrepeatable = [\"allow\"]\ndurations = [\"refresh\"]\n";
        let plant = |dir: &str, body: String| {
            let home = root.join(dir);
            std::fs::create_dir_all(&home).expect("plugin dir");
            std::fs::write(home.join("afkd-plugin.toml"), body).expect("manifest");
        };
        plant(
            "twin",
            format!(
                "name = \"twin\"\nversion = \"0.1.0\"\nproto = 1\nshape = \"provider\"\n\
                 source = \"/srv/twin\"\nexec = \"twin\"\n\n[[trigger]]\nkind = \"twin\"\n{vocab}"
            ),
        );
        plant(
            "webui",
            format!(
                "name = \"webui\"\nversion = \"0.1.0\"\nproto = 1\nshape = \"companion\"\n\
                 source = \"/srv/webui\"\nexec = \"webui\"\n\n[config]\n{vocab}"
            ),
        );
        let (plugins, faults) = ProviderRegistry::load_plugins_from(root);
        assert!(faults.is_empty(), "{faults:?}");
        let providers = ProviderRegistry::with_plugins(plugins);

        // The same misspelling, written into each surface.
        let through_plugin = validate_plugin_blocks(
            &providers,
            &load_src("plugin webui {\n  port 8770\n  prot 8771\n}\n"),
        );
        let config = load_src(
            "service s {\n  work_dir \"/repo\"\n  trigger twin {\n    port 8770\n    prot 8771\n  }\n\
             \n  run { run_cmd \"true\" }\n}\n",
        );
        let decl = providers
            .plugin_trigger("twin")
            .expect("the provider's kind resolves");
        let through_trigger = validate_plugin_settings(
            decl,
            &config.services[0].trigger.settings,
            &config.services[0].trigger.kind,
        )
        .err();

        // Field by field, the two are the same fault but for the tag and the line.
        match (through_plugin.as_slice(), through_trigger.as_ref()) {
            (
                [ConfigError::InvalidSetting {
                    kind: plugin_tag,
                    key: plugin_key,
                    problem: plugin_problem,
                    ..
                }],
                Some(ConfigError::InvalidSetting {
                    kind: trigger_tag,
                    key: trigger_key,
                    problem: trigger_problem,
                    ..
                }),
            ) => {
                assert_eq!(plugin_key, trigger_key, "the same key is named");
                assert_eq!(
                    plugin_problem, trigger_problem,
                    "the wording — hint included — must be byte-identical"
                );
                // The one field that differs, and deliberately: a companion's block names
                // the plugin, a trigger's names the kind.
                assert_eq!(
                    (plugin_tag.as_str(), trigger_tag.as_str()),
                    ("webui", "twin")
                );
            }
            other => panic!("both surfaces must raise one InvalidSetting: {other:?}"),
        }
    }

    /// A plugin `provider` whose `linear` trigger kind declares a board tracker's
    /// vocabulary — the flat keys, and `on_done` as a nested `[[trigger.block]]` with the
    /// lifecycle actions in it.
    ///
    /// `blocks` is spliced in verbatim, so one test can plant the same kind **without** a
    /// nested declaration and prove the two halves of "declare a block or you cannot write
    /// one" against one fixture.
    fn plant_lifecycle_provider(root: &std::path::Path, blocks: &str) -> ProviderRegistry {
        let home = root.join("linear");
        std::fs::create_dir_all(&home).expect("plugin dir");
        std::fs::write(
            home.join("afkd-plugin.toml"),
            format!(
                "name = \"linear\"\nversion = \"0.3.1\"\nproto = 1\nshape = \"provider\"\n\
                 source = \"/srv/linear\"\nexec = \"afkd-linear\"\n\
                 \n[[trigger]]\nkind = \"linear\"\n\
                 settings = [\"board\", \"api_key\", \"token\", \"poll_interval\", \
                 \"without_label\", \"on_claim\", \"on_done\"]\n\
                 required = [\"board\", \"api_key\", \"token\"]\n\
                 repeatable = [\"without_label\"]\ndurations = [\"poll_interval\"]\n{blocks}"
            ),
        )
        .expect("manifest");
        let (plugins, faults) = ProviderRegistry::load_plugins_from(root);
        assert!(faults.is_empty(), "{faults:?}");
        ProviderRegistry::with_plugins(plugins)
    }

    /// The `[[trigger.block]]` tables [`plant_lifecycle_provider`] plants for the two
    /// levels a lifecycle body reaches: the actions, and `move_to`'s position.
    const LIFECYCLE_BLOCKS: &str = "\n[[trigger.block]]\npath = \"on_done\"\n\
         settings = [\"add_label\", \"remove_label\", \"comment\", \"move_to\", \
         \"mark_complete\"]\n\
         repeatable = [\"add_label\", \"remove_label\", \"comment\"]\n\
         \n[[trigger.block]]\npath = \"on_done.move_to\"\nsettings = [\"at\"]\n";

    /// The config template the lifecycle tests are cut from: a realistic lifecycle body —
    /// two labels, a wide-glyph comment, a value-carrying `move_to` — with `{kind}` and the
    /// second action the only holes.
    fn lifecycle_config(kind: &str, action: &str) -> String {
        format!(
            "service ship {{\n  work_dir \"/repo\"\n\
             \x20 trigger {kind} {{\n\
             \x20   board \"https://kanban.test/b/abc/ship\"\n\
             \x20   api_key \"k\"\n\
             \x20   token \"t\"\n\
             \x20   on_done {{\n\
             \x20     add_label \"shipped\"\n\
             \x20     {action} \"reviewed\"\n\
             \x20     comment \"デプロイ 済み — 2 tests added\"\n\
             \x20     move_to \"Done\" {{ at top }}\n\
             \x20   }}\n\
             \x20 }}\n\
             \n  run {{ run_cmd \"true\" }}\n}}\n"
        )
    }

    /// The fault a plugin kind raises for `config`, through `validate_plugin_settings`.
    fn through_plugin(providers: &ProviderRegistry, config: &Config) -> Option<ConfigError> {
        let decl = providers
            .plugin_trigger(&config.services[0].trigger.kind)
            .expect("the provider's kind resolves");
        validate_plugin_settings(
            decl,
            &config.services[0].trigger.settings,
            &config.services[0].trigger.kind,
        )
        .err()
    }

    /// A misspelled action **inside** a lifecycle block is a fault at the typo's own line,
    /// naming the key and carrying the `did you mean …?` hint — the same `reject_unknown`
    /// over the declared vocabulary and the same `invalid_setting` the compiled-in kinds
    /// fault through, so a plugin kind reads like one rather than faulting at run time or
    /// ignoring the line.
    #[test]
    fn a_nested_plugin_typo_is_a_fault_at_its_line_with_a_hint() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = plant_lifecycle_provider(tmp.path(), LIFECYCLE_BLOCKS);

        let config = load_src(&lifecycle_config("linear", "add_labl"));
        let plugin = through_plugin(&providers, &config).expect("the plugin kind refuses it");
        match &plugin {
            ConfigError::InvalidSetting {
                kind,
                key,
                line,
                problem,
            } => {
                assert_eq!(kind, "linear");
                assert_eq!(key, "add_labl", "the misspelled key is named");
                assert_eq!(
                    *line, 9,
                    "the fault is at the typo's own line, not the block's and never 0"
                );
                assert_eq!(
                    problem, "unknown setting `add_labl`; did you mean `add_label`?",
                    "the hint descends with the validation"
                );
            }
            other => panic!("expected one InvalidSetting: {other:?}"),
        }
        assert_eq!(
            plugin.to_string(),
            "invalid linear setting `add_labl`: unknown setting `add_labl`; \
             did you mean `add_label`? (line 9)"
        );

        // The fault is not vacuous: the SAME body spelled correctly validates clean, so the
        // refusal above is about the typo and not about refusing everything.
        let clean = load_src(&lifecycle_config("linear", "add_label"));
        assert!(
            through_plugin(&providers, &clean).is_none(),
            "{:?}",
            through_plugin(&providers, &clean)
        );
    }

    /// A nested block under a key no `[[block]]` declares is a **fault**, not a
    /// pass-through — `docs/plugins.md`'s "declare nothing and your kind's block must be
    /// empty" rule, extended downward. An empty such block is the same fault: the block
    /// was written.
    #[test]
    fn a_nested_block_under_an_undeclared_key_is_a_load_fault() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // The same kind, with `on_done` in `settings` but NO `[[trigger.block]]` for it.
        let providers = plant_lifecycle_provider(tmp.path(), "");

        for (case, body) in [
            ("a written body", "on_done { add_label \"shipped\" }"),
            ("an empty body", "on_done { }"),
        ] {
            let config = load_src(&format!(
                "service ship {{\n  work_dir \"/repo\"\n\
                 \x20 trigger linear {{\n    board \"b\"\n    api_key \"k\"\n    token \"t\"\n\
                 \x20   {body}\n  }}\n\n  run {{ run_cmd \"true\" }}\n}}\n"
            ));
            match through_plugin(&providers, &config) {
                Some(ConfigError::InvalidSetting {
                    key, line, problem, ..
                }) => {
                    assert_eq!(key, "on_done", "{case}: the fault names the key");
                    assert_eq!(line, 7, "{case}: at the key's own line");
                    assert_eq!(
                        problem,
                        "setting `on_done` takes no block; the plugin declares no \
                         `[[block]]` for `on_done`",
                        "{case}"
                    );
                }
                other => panic!("{case}: expected one InvalidSetting, got {other:?}"),
            }
        }

        // The control: declare the block and the very same body validates.
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = plant_lifecycle_provider(tmp.path(), LIFECYCLE_BLOCKS);
        for body in ["on_done { add_label \"shipped\" }", "on_done { }"] {
            let config = load_src(&format!(
                "service ship {{\n  work_dir \"/repo\"\n\
                 \x20 trigger linear {{\n    board \"b\"\n    api_key \"k\"\n    token \"t\"\n\
                 \x20   {body}\n  }}\n\n  run {{ run_cmd \"true\" }}\n}}\n"
            ));
            assert!(
                through_plugin(&providers, &config).is_none(),
                "a declared block accepts its own body: {body}"
            );
        }
    }

    /// A block's `required` key binds only when the block is **written** — an absent
    /// `on_done` is not a missing `add_label` — and when it does bind, the fault points at
    /// that inner block's own opening brace rather than the meaningless line 0.
    #[test]
    fn a_blocks_required_key_binds_only_when_the_block_is_written() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = plant_lifecycle_provider(
            tmp.path(),
            "\n[[trigger.block]]\npath = \"on_done\"\n\
             settings = [\"add_label\", \"comment\"]\nrequired = [\"add_label\"]\n\
             repeatable = [\"add_label\", \"comment\"]\n",
        );
        let with_body = |body: &str| {
            load_src(&format!(
                "service ship {{\n  work_dir \"/repo\"\n\
                 \x20 trigger linear {{\n    board \"b\"\n    api_key \"k\"\n    token \"t\"\n\
                 {body}\x20 }}\n\n  run {{ run_cmd \"true\" }}\n}}\n"
            ))
        };

        // (a) No `on_done` at all: nothing binds.
        assert!(
            through_plugin(&providers, &with_body("")).is_none(),
            "an absent block is not a missing inner key"
        );

        // (b) Written without it: the fault, at the inner block's own brace.
        let config = with_body("    on_done {\n      comment \"デプロイ 済み\"\n    }\n");
        match through_plugin(&providers, &config) {
            Some(ConfigError::InvalidSetting {
                key, line, problem, ..
            }) => {
                assert_eq!(key, "add_label");
                assert_eq!(problem, "missing required setting `add_label`");
                assert_eq!(
                    line, 7,
                    "the inner `on_done {{` line, not the trigger's and never 0"
                );
            }
            other => panic!("expected one InvalidSetting, got {other:?}"),
        }

        // (c) Written with it: clean.
        assert!(through_plugin(
            &providers,
            &with_body(
                "    on_done {\n      add_label \"shipped\"\n      comment \"done\"\n    }\n"
            )
        )
        .is_none(),);
    }

    /// A `[[block]]` the operator never writes changes nothing, and a plugin that declares
    /// none behaves exactly as it did before nested vocabularies existed.
    ///
    /// One parity assertion over one fixture rather than two hand-written expected values:
    /// the same flat config is lowered under both manifests and the two must agree.
    #[test]
    fn a_declared_block_the_config_never_writes_changes_nothing() {
        let flat = "service ship {\n  work_dir \"/repo\"\n\
             \x20 trigger linear {\n    board \"https://kanban.test/b/abc/ship\"\n\
             \x20   api_key \"k\"\n    token \"t\"\n    poll_interval 1m\n\
             \x20   without_label \"blocked\"\n    without_label \"待ち\"\n  }\n\
             \n  run { run_cmd \"true\" }\n}\n";

        let declared = tempfile::tempdir().expect("tempdir");
        let with_blocks = plant_lifecycle_provider(declared.path(), LIFECYCLE_BLOCKS);
        let bare = tempfile::tempdir().expect("tempdir");
        let without_blocks = plant_lifecycle_provider(bare.path(), "");

        let config = load_src(flat);
        let settings = &config.services[0].trigger.settings;
        assert!(
            through_plugin(&with_blocks, &config).is_none(),
            "an unwritten block is inert"
        );
        assert!(through_plugin(&without_blocks, &config).is_none());
        assert_eq!(
            pluginworker::settings_json(
                with_blocks.plugin_trigger("linear").expect("the kind"),
                settings
            ),
            pluginworker::settings_json(
                without_blocks.plugin_trigger("linear").expect("the kind"),
                settings
            ),
            "declaring a nested vocabulary the config never reaches moves nothing"
        );
    }

    #[test]
    fn build_worker_router_rejects_an_unknown_worker_kind() {
        // An agent whose `worker_kind` no provider registered is a configuration error,
        // caught at wiring (before any run), carrying the role, the offending kind, and
        // the agent's source line for the diagnostic.
        let providers = ProviderRegistry::builtin();
        let groups = ChildProcessGroups::new();
        // The Ok arm is not `Debug` (a boxed `dyn Worker`), so match rather than `expect_err`.
        match build_worker_router(&providers, &[agent("a", "nope", 7)], &groups) {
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
        // it, and its agent's settings reach the plugin typed as the manifest declares them:
        // an enum as its word, an int and a bool as themselves, a duration as milliseconds,
        // a list and a map, a wide-glyph string; an unwritten key its default, an unwritten
        // one with none left out. The manifest's own `timeout` and `session` are shadowed by
        // afkd's common agent keys, so neither crosses — not even the `session` the agent
        // wrote, which is afkd's.
        use afkd_lang::{Entries, Value};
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
                &setting("model", "type = \"string\""),
                &setting("tier", "type = \"enum\"\nvalues = [\"small\", \"large\"]"),
                &setting("max_words", "type = \"int\""),
                &setting("strict", "type = \"bool\""),
                &setting("budget", "type = \"duration\"\ndefault = \"30s\""),
                &setting("allow", "type = \"list[string]\""),
                &setting("limits", "type = \"map[int]\""),
                &setting("note", "type = \"string\""),
                &setting("timeout", "type = \"string\""),
                &setting("session", "type = \"string\""),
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
        let (plugins, faults) = ProviderRegistry::load_plugins_from(tmp.path());
        assert!(faults.is_empty(), "{faults:?}");
        let providers = ProviderRegistry::with_plugins(plugins);

        let text = |t: &str| Value::Str(t.into());
        let reviewer = Agent {
            plugin_settings: vec![
                ("model".into(), SettingValue::Value(text("fast — 速い"))),
                ("tier".into(), SettingValue::Word("large".into())),
                ("max_words".into(), SettingValue::Value(Value::Int(40))),
                ("strict".into(), SettingValue::Value(Value::Bool(true))),
                (
                    "allow".into(),
                    SettingValue::Value(Value::List(vec![text("src/**"), text("ドキュメント")])),
                ),
                (
                    "limits".into(),
                    SettingValue::Value(Value::Map(Entries::from([
                        ("files".into(), Value::Int(12)),
                        ("lines".into(), Value::Int(4000)),
                    ]))),
                ),
                ("session".into(), SettingValue::Word("shared".into())),
            ],
            ..agent("reviewer", "@acme/echoer.echoer", 4)
        };
        let groups = ChildProcessGroups::new();
        let (router, _reqs, _warns) = build_worker_router(&providers, &[reviewer], &groups)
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
                "tier": "large",
                "max_words": 40,
                "strict": true,
                // Unwritten, so its default.
                "budget": 30000,
                "allow": ["src/**", "ドキュメント"],
                "limits": {"files": 12, "lines": 4000},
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

    #[test]
    fn worker_router_replies_no_reply_for_an_unrouted_kind() {
        // The router's defensive arm: a task whose kind matches no registered provider
        // yields `NoReply` rather than panicking. Unreachable in production (every kind is
        // validated at wiring), but the total match keeps routing sound. Built from a real
        // `claude` agent (settings-only validation, no live worker), then queried with an
        // unknown kind — so no real worker is ever invoked.
        let providers = ProviderRegistry::builtin();
        let groups = ChildProcessGroups::new();
        let (router, _reqs, _warns) = build_worker_router(
            &providers,
            &[agent("planner", afkd_claude::WORKER_KIND, 1)],
            &groups,
        )
        .expect("the claude agent builds a router");
        let task = WorkerTask::new("planner", "not-a-registered-kind", "hi", ".");
        assert_eq!(router.run(&task).unwrap(), RunOutcome::NoReply);
    }

    /// A minimal never-emitting [`ServiceCtx`] naming `service` — enough to drive a
    /// trigger factory's construct + warning path without a live sink/report.
    fn ctx(service: &str) -> ServiceCtx {
        ServiceCtx {
            root: PathBuf::from("/work"),
            scratch_root: PathBuf::from("/scratch"),
            service_name: service.to_string(),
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
        use afkd_config::{SettingsEntry, SettingsValue};
        SettingsTree::from_entries(
            entries
                .iter()
                .enumerate()
                .map(|(i, (k, v))| SettingsEntry {
                    key: (*k).to_string(),
                    line: 10 + i,
                    value: Some(SettingsValue::List(
                        v.split_whitespace().map(str::to_string).collect(),
                    )),
                    block: None,
                })
                .collect(),
        )
    }

    #[test]
    fn monthly_trigger_factory_warns_once_on_an_overshoot_day() {
        // `day 31` builds the trigger AND raises exactly one overshoot warning naming
        // the service and the day (`file` empty, stamped later at the wiring seam).
        let groups = ChildProcessGroups::new();
        let built = monthly_trigger_factory(
            &settings(&[("day", "31"), ("at", "09:00")]),
            &ctx("month_end"),
            &groups,
        )
        .expect("day 31 builds");
        assert!(!built.prepares_scratch);
        assert_eq!(built.warnings.len(), 1);
        match &built.warnings[0] {
            ConfigWarning::MonthlyDayOvershoot {
                service,
                days,
                line,
                file,
            } => {
                assert_eq!(service, "month_end");
                assert_eq!(days, &vec![31]);
                assert_eq!(*line, 10); // the `day` entry's line in the tree above
                assert!(file.as_os_str().is_empty()); // stamped later at the seam
            }
            other => panic!("expected MonthlyDayOvershoot, got {other:?}"),
        }
    }

    #[test]
    fn monthly_trigger_factory_warns_once_on_an_overshoot_ordinal() {
        // A `fifth-mon` builds the trigger AND raises exactly
        // one `MonthlyOrdinalOvershoot` naming the service and the canonical token, at
        // the `day` line, with an empty `file` (stamped later at the wiring seam). The
        // non-fifth ordinals in the same list contribute nothing.
        let groups = ChildProcessGroups::new();
        let built = monthly_trigger_factory(
            &settings(&[("day", "first-mon fifth-mon last-fri"), ("at", "09:00")]),
            &ctx("sweep"),
            &groups,
        )
        .expect("fifth-mon builds");
        assert_eq!(built.warnings.len(), 1);
        match &built.warnings[0] {
            ConfigWarning::MonthlyOrdinalOvershoot {
                service,
                tokens,
                line,
                file,
            } => {
                assert_eq!(service, "sweep");
                assert_eq!(tokens, &vec!["fifth-mon".to_string()]);
                assert_eq!(*line, 10); // the `day` entry's line in the tree above
                assert!(file.as_os_str().is_empty()); // stamped later at the seam
            }
            other => panic!("expected MonthlyOrdinalOvershoot, got {other:?}"),
        }
    }

    #[test]
    fn monthly_trigger_factory_non_fifth_ordinals_raise_no_warning() {
        // A plain `1`, `last`, `first-`…`fourth-` (which always occur) and `last-<wd>`
        // (which always exists) all build silently ⇒ zero warnings.
        let groups = ChildProcessGroups::new();
        let built = monthly_trigger_factory(
            &settings(&[
                (
                    "day",
                    "1 last first-mon second-tue third-wed fourth-thu last-fri",
                ),
                ("at", "09:00"),
            ]),
            &ctx("reports"),
            &groups,
        )
        .expect("non-fifth ordinals build");
        assert!(built.warnings.is_empty());
    }

    #[test]
    fn monthly_trigger_factory_raises_both_overshoot_kinds() {
        // A numeric and an ordinal overshoot are separate, sibling warnings — the numeric
        // one first, each naming its own tokens.
        let groups = ChildProcessGroups::new();
        let built = monthly_trigger_factory(
            &settings(&[("day", "31 fifth-sun"), ("at", "09:00")]),
            &ctx("both"),
            &groups,
        )
        .expect("builds");
        assert_eq!(built.warnings.len(), 2);
        assert!(matches!(
            built.warnings[0],
            ConfigWarning::MonthlyDayOvershoot { .. }
        ));
        assert!(matches!(
            built.warnings[1],
            ConfigWarning::MonthlyOrdinalOvershoot { .. }
        ));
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
        assert!(ordinal_days(&[]).is_empty());
    }

    #[test]
    fn manual_trigger_factory_builds_on_empty_and_rejects_a_key() {
        // A `manual` trigger takes no settings: an empty tree builds (no scratch, no
        // warnings); an unknown key is an `InvalidSetting` tagged with the `manual` kind.
        let groups = ChildProcessGroups::new();
        let built = manual_trigger_factory(&settings(&[]), &ctx("deploy"), &groups)
            .expect("empty manual settings build");
        assert!(!built.prepares_scratch);
        assert!(built.warnings.is_empty());
        // The one `true`: the on-demand `t` naming signal (ADR-0050 §6a).
        assert!(built.manual);

        match manual_trigger_factory(&settings(&[("nope", "true")]), &ctx("deploy"), &groups) {
            Err(ConfigError::InvalidSetting { kind, key, .. }) => {
                assert_eq!(kind, "manual");
                assert_eq!(key, "nope");
            }
            Err(other) => panic!("expected InvalidSetting, got {other:?}"),
            // The Ok arm carries a `BuiltTrigger` (trait objects, not Debug), so name it.
            Ok(_) => panic!("an unknown manual key must be refused"),
        }
    }

    /// A settings tree whose entries carry **scalar** values (not the `settings` helper's
    /// whitespace lists), for driving the webhook factory whose `id`/`listen` are scalars.
    fn scalar_settings(entries: &[(&str, &str)]) -> SettingsTree {
        use afkd_config::{SettingsEntry, SettingsValue};
        SettingsTree::from_entries(
            entries
                .iter()
                .enumerate()
                .map(|(i, (k, v))| SettingsEntry {
                    key: (*k).to_string(),
                    line: 10 + i,
                    value: Some(SettingsValue::Scalar((*v).to_string())),
                    block: None,
                })
                .collect(),
        )
    }

    #[test]
    fn webhook_trigger_factory_builds_and_warns_on_a_short_id() {
        // A short id builds the trigger (no scratch, not manual) AND raises exactly one
        // weak-id warning naming the service and the id length (`file` empty, stamped later
        // at the wiring seam). `webhook_bind: false` (the ctx default) uses the detached
        // source, so no socket is bound.
        let groups = ChildProcessGroups::new();
        let built = webhook_trigger_factory(
            &scalar_settings(&[("id", "short-id")]),
            &ctx("deploy"),
            &groups,
        )
        .expect("a short id still builds");
        assert!(!built.prepares_scratch);
        assert!(!built.manual);
        assert_eq!(built.warnings.len(), 1);
        match &built.warnings[0] {
            ConfigWarning::WeakWebhookId {
                service,
                id_len,
                line,
                file,
            } => {
                assert_eq!(service, "deploy");
                assert_eq!(*id_len, 8);
                assert_eq!(*line, 10); // the `id` entry's line in the tree above
                assert!(file.as_os_str().is_empty()); // stamped later at the seam
            }
            other => panic!("expected WeakWebhookId, got {other:?}"),
        }
    }

    #[test]
    fn webhook_trigger_factory_strong_id_raises_no_warning() {
        // A 32+-char id is strong ⇒ zero warnings.
        let groups = ChildProcessGroups::new();
        let built = webhook_trigger_factory(
            &scalar_settings(&[("id", "0123456789abcdef0123456789abcdef")]),
            &ctx("deploy"),
            &groups,
        )
        .expect("a strong id builds");
        assert!(built.warnings.is_empty());
    }

    #[test]
    fn webhook_trigger_factory_rejects_missing_id() {
        // No `id` is an InvalidSetting tagged with the `webhook` kind.
        let groups = ChildProcessGroups::new();
        match webhook_trigger_factory(&scalar_settings(&[]), &ctx("deploy"), &groups) {
            Err(ConfigError::InvalidSetting { kind, key, .. }) => {
                assert_eq!(kind, WEBHOOK_KIND);
                assert_eq!(key, "id");
            }
            Err(other) => panic!("expected InvalidSetting, got {other:?}"),
            Ok(_) => panic!("a webhook with no id must be refused"),
        }
    }

    #[test]
    fn webhook_trigger_factory_rejects_a_bad_listen_address() {
        // A malformed `host:port` faults at build (so `validate` catches it too).
        let groups = ChildProcessGroups::new();
        match webhook_trigger_factory(
            &scalar_settings(&[
                ("id", "a-long-enough-random-capability-url-value"),
                ("listen", "not-an-address"),
            ]),
            &ctx("deploy"),
            &groups,
        ) {
            Err(ConfigError::InvalidSetting { kind, key, .. }) => {
                assert_eq!(kind, WEBHOOK_KIND);
                assert_eq!(key, "listen");
            }
            Err(other) => panic!("expected InvalidSetting, got {other:?}"),
            Ok(_) => panic!("a bad listen address must be refused"),
        }
    }

    #[test]
    fn event_kind_lowers_every_token() {
        // Each config event token lowers to its engine EventKind (both coarse
        // create/modify/delete vocabularies meet here).
        assert_eq!(event_kind(EventKindToken::Create), EventKind::Create);
        assert_eq!(event_kind(EventKindToken::Modify), EventKind::Modify);
        assert_eq!(event_kind(EventKindToken::Delete), EventKind::Delete);
    }

    #[test]
    fn days_to_weekdays_maps_every_ordinal() {
        // Each validated 0..=6 ordinal lowers to its engine Weekday; the defensive
        // out-of-range arm maps to Monday (cannot arise post-validation).
        assert_eq!(
            days_to_weekdays(&[0, 1, 2, 3, 4, 5, 6]),
            vec![
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri,
                Weekday::Sat,
                Weekday::Sun,
            ]
        );
        assert_eq!(days_to_weekdays(&[99]), vec![Weekday::Mon]);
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
        /// Count runs and announce each one on the returned receiver, so a watch test can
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

        fn run_body(
            &self,
            _base: &RunContext,
            _body: &[afkd_config::Step],
        ) -> afkd_engine::signal::Signal {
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
        use afkd_config::{SettingsEntry, SettingsValue};
        use afkd_engine::queue::QueueSlot;
        use afkd_engine::sync::StopToken;
        use afkd_engine::testutil::{
            FakeClock, RecordingReporter, RecordingSink, ScriptRunner, Tick,
        };

        let slot = QueueSlot::new("ops::heavy");
        let capture = RecordingSink::shared();
        // A recording handle rather than the noop: the slot alone proves half the plumb,
        // and a factory that wired the lane but dropped `ctx.report` would leave the wait
        // as unannounced as the bug this whole edge exists to fix.
        let recorder = RecordingReporter::shared();
        let ctx = ServiceCtx {
            root: PathBuf::from("/work"),
            scratch_root: PathBuf::from("/scratch"),
            service_name: "triage".to_string(),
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
                        key: (*k).to_string(),
                        line: 10 + i,
                        value: Some(SettingsValue::Scalar((*v).to_string())),
                        block: None,
                    })
                    .collect(),
            )
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = plant_lifecycle_provider(tmp.path(), "");
        let groups = ChildProcessGroups::new();
        let built = plugin_trigger_factory(
            providers.plugin_trigger("linear").expect("the kind"),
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
        while !capture.saw("waiting for queue ops::heavy") {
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
            vec!["queued:triage:ops::heavy".to_string()],
            "the reporter did not reach the built trigger"
        );
        // Cut the wait rather than granting it: the beat ends having polled nothing — and
        // a stop-cut wait gets no close, so the vector above is also the final one.
        stop.stop();
        driver.join().unwrap();
        drop(held);
        assert_eq!(
            recorder.snapshot(),
            vec!["queued:triage:ops::heavy".to_string()],
            "a stop-cut wait announced a close"
        );
    }

    #[test]
    fn watch_glob_runs_on_a_direct_child_of_an_absolute_paths_root() {
        use afkd_config::{SettingsEntry, SettingsValue};
        use afkd_engine::sync::StopToken;
        use std::os::unix::fs::PermissionsExt;

        // The self-update bug, end to end: a service with the DEFAULT root `.` (what
        // omitting `work_dir` yields) watches an ABSOLUTE `paths` dir with `glob
        // "afkd"`; reinstalling the binary (a direct child) must run the trigger.
        // Before the fix the filter anchored at `.`, so the absolute event path never
        // stripped and `afkd` matched the full absolute string = never (Idle, 0 runs).
        // Drives the real `LazyFsWatch` + real `WatchTrigger`, not a scripted fake.
        let dir = tempfile::tempdir().unwrap();
        let watched = dir.path().to_path_buf();
        let ctx = ServiceCtx {
            root: PathBuf::from("."),
            scratch_root: PathBuf::from("/scratch"),
            service_name: "selfupdate".to_string(),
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
        };
        let groups = ChildProcessGroups::new();
        // Scalar values (not the `settings` helper's whitespace lists) so `debounce`
        // reads as a duration; a short window keeps the poll below tight.
        let settings = SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "paths".to_string(),
                line: 10,
                value: Some(SettingsValue::Scalar(watched.to_str().unwrap().to_string())),
                block: None,
            },
            SettingsEntry {
                key: "glob".to_string(),
                line: 11,
                value: Some(SettingsValue::Scalar("afkd".to_string())),
                block: None,
            },
            SettingsEntry {
                key: "debounce".to_string(),
                line: 12,
                value: Some(SettingsValue::Scalar("50ms".to_string())),
                block: None,
            },
        ]);
        let built =
            fswatch_trigger_factory(&settings, &ctx, &groups).expect("the watch trigger builds");

        let (counting, ran) = CountingSteps::new();
        let runner = Arc::new(counting);
        let stop = StopToken::new();
        let driver = {
            let trigger = Arc::clone(&built.trigger);
            let runner = Arc::clone(&runner);
            let stop = stop.clone();
            std::thread::spawn(move || {
                trigger.drive(runner.as_ref(), &SystemClock::new(), &stop);
            })
        };

        // Replay the install — stage `.afkd.new`, mark it executable, atomically rename it
        // over `afkd` — and block on the runner's own run signal. The watcher arms lazily,
        // so instead of sleeping a guessed arming window we simply **re-issue** the install
        // whenever a window passes with no run: an event lost to a not-yet-armed watcher is
        // replaced rather than waited out. Real inotify, real clock, the real 50ms debounce.
        let staged = watched.join(".afkd.new");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            std::fs::write(&staged, b"#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::rename(&staged, watched.join("afkd")).unwrap();
            if ran.recv_timeout(Duration::from_millis(200)).is_ok() {
                break;
            }
        }
        stop.stop();
        driver.join().unwrap();
        assert!(
            runner.runs() >= 1,
            "an absolute-paths `glob \"afkd\"` must run on a direct-child install"
        );
    }

    /// A hermetic `ServiceCtx` for the `fswatch` factory tests, with the DEFAULT root
    /// `.` (what omitting `work_dir` yields), so an absolute `paths` entry is what
    /// resolves each watched root.
    fn watch_ctx(service_name: &str) -> ServiceCtx {
        ServiceCtx {
            root: PathBuf::from("."),
            scratch_root: PathBuf::from("/scratch"),
            service_name: service_name.to_string(),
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
        use afkd_config::{SettingsEntry, SettingsValue};
        let mut entries = vec![
            SettingsEntry {
                key: "paths".to_string(),
                line: 10,
                value: Some(SettingsValue::List(
                    paths
                        .iter()
                        .map(|p| p.to_str().unwrap().to_string())
                        .collect(),
                )),
                block: None,
            },
            SettingsEntry {
                key: "debounce".to_string(),
                line: 12,
                value: Some(SettingsValue::Scalar("50ms".to_string())),
                block: None,
            },
        ];
        if let Some(glob) = glob {
            entries.push(SettingsEntry {
                key: "glob".to_string(),
                line: 11,
                value: Some(SettingsValue::Scalar(glob.to_string())),
                block: None,
            });
        }
        SettingsTree::from_entries(entries)
    }

    /// Drive `trigger` on its own thread against a fresh counting runner, and return the
    /// runner, the per-run signal, the driver handle and its stop — the shape every
    /// watch factory test below shares.
    #[allow(clippy::type_complexity)]
    fn drive_watch(
        trigger: &Arc<dyn afkd_engine::trigger::Trigger + Send + Sync>,
    ) -> (
        Arc<CountingSteps>,
        std::sync::mpsc::Receiver<()>,
        std::thread::JoinHandle<()>,
        afkd_engine::sync::StopToken,
    ) {
        let (counting, ran) = CountingSteps::new();
        let runner = Arc::new(counting);
        let stop = afkd_engine::sync::StopToken::new();
        let driver = {
            let trigger = Arc::clone(trigger);
            let runner = Arc::clone(&runner);
            let stop = stop.clone();
            std::thread::spawn(move || {
                trigger.drive(runner.as_ref(), &SystemClock::new(), &stop);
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
    fn a_file_root_keeps_running_after_an_atomic_save() {
        // A watch on a file used to be a watch on that INODE: the first editor save —
        // write a temp beside it, rename it over the target — unlinked it and the OS
        // dropped the watch for good, silently. So the test does the real thing TWICE:
        // a second save after the first must run again. No `glob`, deliberately —
        // that isolates the atomic-save bug from the empty-anchor one.
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("daemon.afkd");
        std::fs::write(&conf, "\n").unwrap();

        let built = fswatch_trigger_factory(
            &watch_settings(&[&conf], None),
            &watch_ctx("config_reload"),
            &ChildProcessGroups::new(),
        )
        .expect("the watch trigger builds");
        let (runner, ran, driver, stop) = drive_watch(&built.trigger);

        /// One editor save: stage a temp beside the target, then `rename` over it.
        fn save(dir: &std::path::Path, conf: &std::path::Path, body: &str) {
            let temp = dir.join(".daemon.afkd.swp");
            std::fs::write(&temp, body).unwrap();
            std::fs::rename(&temp, conf).unwrap();
        }

        // Save #1, re-issued until the lazily-armed watcher catches it.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut first = false;
        while std::time::Instant::now() < deadline {
            save(dir.path(), &conf, "\n// sparad\n");
            if ran.recv_timeout(Duration::from_millis(200)).is_ok() {
                first = true;
                break;
            }
        }
        assert!(first, "the first atomic save must run");

        // Save #2 — a single one, no re-issue: the watcher is provably armed now, so a
        // miss here is the dropped inode watch, not a race. This is the assertion that
        // is red on `master`.
        save(dir.path(), &conf, "\n// igen\n");
        let second = ran.recv_timeout(Duration::from_secs(10)).is_ok();
        stop.stop();
        driver.join().unwrap();
        assert!(
            second,
            "a file root must keep running after an atomic save; only {} run(s) arrived",
            runner.runs()
        );
    }

    #[test]
    fn a_watch_over_an_absent_root_faults_the_drive() {
        // The service the operator sees does NOT sit armed
        // and idle behind one line — the drive gives up, naming the configured path, so
        // the supervisor parks it `Crashed`. On `master` this drive returns `Drained`.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("docs — inte här 😀");
        let built = fswatch_trigger_factory(
            &watch_settings(&[&missing], Some("**/*.md")),
            &watch_ctx("rebuild_docs"),
            &ChildProcessGroups::new(),
        )
        .expect("the watch trigger builds (validate stays FS-free)");

        let (counting, _ran) = CountingSteps::new();
        let stop = afkd_engine::sync::StopToken::new();
        let outcome = built.trigger.drive(&counting, &SystemClock::new(), &stop);
        let afkd_engine::trigger::DriveOutcome::Faulted(reason) = outcome else {
            unreachable!("an absent watched root must fault the service, got {outcome:?}")
        };
        assert!(
            reason.contains(&missing.display().to_string()),
            "the reason must name the configured path: {reason}"
        );
        assert_eq!(counting.runs(), 0);
    }
}
