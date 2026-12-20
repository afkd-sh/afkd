//! The daemon and the wiring under it, with no terminal styling: the run loop, the control
//! listener, autoscale, the reload reconcile, status, claims and due, and the config load,
//! plan and refusals every config-level mode (`validate`, `doctor`, a script) shares, with the
//! [`Outcome`](afkd_wire::Outcome) the binary maps to exit codes. The daemon's clients are
//! `afkd-client`'s and the installed-plugin tier is `afkd-plugin-host`'s.
//!
//! The façade the binary talks to and the one vendor-aware composition root (ADR-0006):
//! it holds the provider registry, validates every agent and trigger through its provider
//! at wiring time, and builds the services the engine supervises. It only wires.
//!
//! A new vendor is a provider crate implementing [`afkd_engine::worker::Worker`] or
//! [`afkd_engine::trigger::Trigger`], one `Cargo.toml` line here, and one insert in
//! `ProviderRegistry::builtin`; neither `config` nor `engine` learns it exists.

#![deny(clippy::expect_used)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        reason = "a failing test panics, so an expect is its assertion"
    )
)]
use std::collections::{BTreeMap, HashMap};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use afkd_engine::active_runs::ActiveRuns;
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::log::stdio_sink;
use afkd_engine::queue::{Lane, Place, QueueRegistry};
use afkd_engine::readiness::HostRequirement;
use afkd_engine::run_ref;
use afkd_engine::sandbox::{SandboxPolicy, SandboxStack};
use afkd_engine::step::Body;
use afkd_engine::supervisor::SupervisedService;
use afkd_engine::trace::TraceHandle;
use afkd_engine::worker::Worker;
use afkd_lang::ir;
use afkd_lang::{
    instance_base, name_segment, Agent, Config, ConfigError, Finding, LoadOutcome, Sandbox,
    Service, SettingsTree, SettingsValue, TestOutcome, Tests, WantEdit,
};
use afkd_plugin_host::configload::{self, Reading};
use afkd_plugin_host::plugins::PluginsRoot;
use afkd_plugin_host::reach::{collect_reachable_refs, ReachableRefs, Within};
use afkd_sandbox::Confiner;
use afkd_system::service::ScratchPolicy;
use afkd_system::{
    memory_finding, probe_host, ChildProcessGroups, LinePrefix, ServiceDef, ServiceRunner,
    SystemClock, SystemLogClock,
};
use afkd_wire::card::ValidationReport;
use afkd_wire::paths::{ephemeral_runs_base, read_lock_pid};

pub use afkd_lang::fmt::{FmtFault, FmtFile, FmtOutcome, FmtReport};
pub use afkd_lang::lint::{lint_verdict, LintRule, LINT_RULES, MAX_LINE_CHARS};
pub use afkd_lang::{declares_main, is_script, service_names, Lint, LintFinding};
pub use agents::agents;
pub use bootstrap::{bootstrap_home, BootstrapError};
pub(crate) use claims::set_claim_journal;
pub use claims::FileClaimJournal;
pub(crate) use confinement::joined_confiner;
pub use confinement::{
    bwrap_available, bwrap_path, select_confiner, ConfinementUnavailable, ConfinerSelection,
};
pub(crate) use daemonlog::DaemonLog;
pub use doc::doc_installed;
pub use due::FileDueJournal;
pub(crate) use due::{current_due_journal, set_due_journal};
pub use factories::ProviderRegistry;
use factories::{build_worker_router, BuiltTrigger, ServiceCtx, TriggerProvision};
pub use fileinstall::{install_file, InstallFileError, InstalledFile};
pub use fmt::{format_paths, format_text, STDIN_NAME};
pub use headless::run_headless;
pub use lint::lint_files;
pub use script::{run_script, terminal_columns, ScriptEnd, ScriptOutput};
pub use selfuninstall::{
    remove_item, stop_daemon, survey_self_uninstall, sweep_state_dir, Item, ItemKind, Removal,
    StopRefusal, Survey,
};
pub use selfupdate::{
    ask_to_restart, self_update, Build, Channel, CopyKind, Done, Request, RunningCopy,
    SelfUpdateFault,
};

// Reached as `paths::config_dir()` etc., so a call site's family is visible where used.
use afkd_wire::paths::{self, Family, SKILLS_SUBDIR_LEAF};

// Injected as the engine's `PluginCalls` seam.
use afkd_plugin_host::plugincall::ProviderSettings;

pub use afkd_engine::worker;
pub use afkd_lang;

// Re-exported so the binary reaches the readiness types through this one façade.
pub use afkd_system::cgroup::MemoryCeilings;
pub use afkd_system::{ProbeFinding, ProbeOutcome, ReadinessReport};
// Re-exported so `afkd tool-proxy`, the bridge to an agent's tools, runs through this façade.
pub use afkd_system::tools::proxy as tool_proxy;

mod agents;

mod bootstrap;

mod fmt;

mod lint;

mod doc;

mod fileinstall;

mod selfuninstall;

mod selfupdate;

mod companion;

mod factories;

mod reconcile;

mod confinement;

mod cloud;

mod configurations;

mod daemonlog;

mod headless;

mod runtimes;

mod autoscale;

mod atomic;

mod status;

mod claims;

mod due;

mod tally;

mod host;

mod script;

// `afkd jail-eval`, the process a jail's whole block runs in.
pub mod jaileval;

// The run-dir writer's parity guardrail: the dir a run is written to is the one it is read from.
#[cfg(test)]
mod parity;

// Loading a config from text in a unit test.
#[cfg(test)]
mod testconfig;

/// The skill frontmatter key naming a skill's required host executables, a
/// local constant so a malformed value maps onto `InvalidSetting` under the right key.
const SKILL_REQUIRES_EXECUTABLES_KEY: &str = "requires-executables";

/// The argument a skill-declared executable is probed with; no version floor.
const SKILL_PROBE_ARG: &str = "--version";

/// The worker kind an agent naming none gets, sourced from the Claude provider so the
/// core stores no vendor token.
pub const DEFAULT_WORKER_KIND: &str = afkd_claude::WORKER_KIND;

/// The display width the daemon cuts each line of a run's tree at: its console and its logs
/// have no terminal to ask.
const DAEMON_NARRATION_WIDTH: usize = 120;

/// The project-local skills directory afkd searches if present (search root 1); afkd
/// only reads it.
const PROJECT_SKILLS_SUBDIR: &str = ".afkd/skills";

/// The project-relative runs fallback of [`runs_base`], used only when no home anchor is
/// set, so runs do not scatter into the CWD. Deliberately not [`paths::RUNS_LEAF`]: the
/// two spell different roots, and one constant let them drift together before.
const PROJECT_RUNS_SUBDIR: &str = ".afkd/runs";

/// The built-in interval trigger's kind, wired through the registry like any other.
const INTERVAL_KIND: &str = "interval";

/// The built-in `daily` trigger's kind.
const DAILY_KIND: &str = "daily";

/// The built-in `hourly` trigger's kind.
const HOURLY_KIND: &str = "hourly";

/// The built-in `monthly` trigger's kind.
const MONTHLY_KIND: &str = "monthly";

/// The built-in `fswatch` trigger's kind; the watch library lives only in `afkd-system`.
const FSWATCH_KIND: &str = "fswatch";

/// The built-in `webhook` trigger's kind: a run per authenticated request for its `id`.
const WEBHOOK_KIND: &str = "webhook";

/// The built-in `manual` trigger's kind: runs only on the operator's `t`. Its factory sets
/// `built.manual`, which stamps the run name's `-m`.
const MANUAL_KIND: &str = "manual";

/// Loads and validates the configuration rooted at `path`: the run path's chokepoint. Its lint
/// findings are dropped, since only `afk lint` prints them. `providers` carries the installed
/// plugins imports resolve against; the load never discovers them itself.
///
/// # Errors
///
/// Returns the [`ConfigError`] of the first fault that stops the load.
pub fn load(path: impl AsRef<Path>, providers: &ProviderRegistry) -> Result<Config, ConfigError> {
    configload::strict(path.as_ref(), &providers.plugins, agents())
}

/// [`load`] for a config held in memory, `files` keyed by their path from the config root and
/// entered at `daemon.afk`: a configuration's files, whose imports resolve among themselves.
/// Every fault is collected, as `afk validate` collects them.
///
/// # Errors
///
/// Returns the headline `afk validate` heads each fault's card with, one per fault, in order.
pub fn load_memory(
    files: &BTreeMap<String, String>,
    providers: &ProviderRegistry,
) -> Result<Config, Vec<String>> {
    let outcome = configload::collecting_memory(files, &providers.plugins, agents());
    if outcome.errors.is_empty() {
        // A load carries a config exactly when it carries no error.
        Ok(outcome.config.unwrap_or_default())
    } else {
        Err(outcome.errors.iter().map(configload::headline).collect())
    }
}

/// [`load`] for a file run by hand, `afkd FILE`: a `main` proc makes it a script even
/// beside services, each skipped (reference §18).
///
/// # Errors
///
/// Returns the [`ConfigError`] of the first fault that stops the load.
pub fn load_script(
    path: impl AsRef<Path>,
    providers: &ProviderRegistry,
) -> Result<Config, ConfigError> {
    configload::strict_script(path.as_ref(), &providers.plugins, agents())
}

/// Stamps `problem` with the `path:line` of `key` in the wiring-layer `bind { }` block,
/// falling back to the block's own line when the key is absent.
pub(crate) fn setting_stamp(
    config_path: &Path,
    settings: &SettingsTree,
    block_line: usize,
    key: &str,
    problem: &str,
) -> String {
    let line = match settings.line_of(key) {
        0 => block_line,
        line => line,
    };
    format!("{}:{line}: {problem}", config_path.display())
}

/// Loads and validates the configuration at `path` through both layers, the load-time check
/// and the wiring (`build_services`), then discards the built runtime: the run path minus
/// the supervisor, so a fault start-up would hit is caught here first.
///
/// Hermetic by contract: no network, spawn, credential or mutation. It holds because every
/// factory is pure at construction and confinement selection lives in `build_first`, never
/// reached here; the skill-executable collection only reads manifests.
///
/// `providers` is passed explicitly by every caller, so no build reads the plugins root
/// and a test is never steered by what is installed.
///
/// # Errors
///
/// Returns the [`ConfigError`] of the first fault the load or the wiring meets.
pub fn validate(path: impl AsRef<Path>, providers: &ProviderRegistry) -> Result<(), ConfigError> {
    load_and_build(providers, path)?;
    Ok(())
}

/// The `validate` surface: load in collecting mode and, only on a config that lowered
/// cleanly, run the wiring pass too, so a wiring fault on a broken structure is never
/// noise. Unlike [`validate`], a missing main file is a finding.
pub fn validate_report(path: impl AsRef<Path>, providers: &ProviderRegistry) -> ValidationReport {
    validate_report_as(path.as_ref(), providers, Reading::Daemon).0
}

/// [`validate_report`], the entry file read as `reading` says (reference §18, §19), the
/// outcome of each test a [`Reading::Tests`] load ran, and the wants a load that updates found,
/// each kept only when the report has no error.
fn validate_report_as(
    path: &Path,
    providers: &ProviderRegistry,
    reading: Reading<'_>,
) -> (ValidationReport, Vec<TestOutcome>, Vec<WantEdit>) {
    let outcome: LoadOutcome = match reading {
        Reading::Daemon => configload::collecting(path, &providers.plugins, agents()),
        Reading::ByHand => configload::collecting_script(path, &providers.plugins, agents()),
        Reading::Tests(tests) => {
            configload::collecting_tests(path, &providers.plugins, agents(), tests)
        }
    };

    // The wiring pass is not attempted over an incomplete config.
    if !outcome.errors.is_empty() || outcome.stopped_early || outcome.config.is_none() {
        let report = ValidationReport {
            errors: outcome.errors,
            lints: outcome.lints,
            stopped_early: outcome.stopped_early,
            files: outcome.files,
        };
        return (report, Vec::new(), Vec::new());
    }

    let config = outcome.config.unwrap_or_default();
    let errors = collect_wiring_errors(providers, &config, path);
    let (tests, wants) = if errors.is_empty() {
        (outcome.tests, outcome.wants)
    } else {
        (Vec::new(), Vec::new())
    };
    let report = ValidationReport {
        errors,
        lints: outcome.lints,
        stopped_early: false,
        files: outcome.files,
    };
    (report, tests, wants)
}

/// The whole local `validate` surface, discovery included: the four surfaces that ask
/// (CLI `validate`, its `doctor` and run-path gates, the daemon's answer) go through it,
/// so a local card and an `@host` card are byte-identical by construction. The registry
/// comes back for the caller's next step.
pub fn validate_report_installed(path: impl AsRef<Path>) -> (ValidationReport, ProviderRegistry) {
    validate_from_root(path.as_ref(), &PluginsRoot::installed(), Reading::Daemon)
}

/// [`validate_report_installed`] for a file run by hand, `afkd FILE`: a `main` proc makes
/// it a script even beside services (reference §18).
pub fn validate_script_installed(path: impl AsRef<Path>) -> (ValidationReport, ProviderRegistry) {
    validate_from_root(path.as_ref(), &PluginsRoot::installed(), Reading::ByHand)
}

/// What [`test_report_installed`] returns: the load's report, and how each test it ran ended.
#[derive(Debug)]
pub struct TestReport {
    /// The report of the load, whose errors include the tests': a test that reaches `sh`, and a
    /// test file that does not load.
    pub report: ValidationReport,
    /// The tests the load ran, in load order: empty unless it ran some ([`Tests::Run`]) and the
    /// report holds no error.
    pub tests: Vec<TestOutcome>,
    /// The wants an `inspect` of the tests wrote that its call does not say, in the order the
    /// tests ran: empty unless the load updated ([`Tests::Update`]) and the report holds no
    /// error. [`update_wants`] writes them.
    pub wants: Vec<WantEdit>,
}

/// The `afk test` and `afk lint` surface (reference §19.4): [`validate_report_installed`]
/// with the test files and test blocks loaded as `tests` says, and run when it is
/// [`Tests::Run`] or [`Tests::Update`]. The manifest faults are spliced and the wiring pass runs
/// as `validate` does, so a configuration that does not validate has no test run. The registry
/// comes back for the caller's next step.
pub fn test_report_installed(
    path: impl AsRef<Path>,
    tests: Tests<'_>,
) -> (TestReport, ProviderRegistry) {
    test_report_from_root(path.as_ref(), &PluginsRoot::installed(), tests)
}

/// [`test_report_installed`] over the plugins under `root`.
pub(crate) fn test_report_from_root(
    path: &Path,
    root: &PluginsRoot,
    tests: Tests<'_>,
) -> (TestReport, ProviderRegistry) {
    let (providers, manifest_faults) = ProviderRegistry::from_root(root);
    let (mut report, ran, found) = validate_report_as(path, &providers, Reading::Tests(tests));
    splice_manifest_faults(&mut report, manifest_faults);
    // A manifest fault is an error, which keeps no outcome.
    let (tests, wants) = if report.errors.is_empty() {
        (ran, found)
    } else {
        (Vec::new(), Vec::new())
    };
    (
        TestReport {
            report,
            tests,
            wants,
        },
        providers,
    )
}

/// Writes each of `wants`, the wants of [`TestReport::wants`], into the file it is of, as
/// `afk test --update` does (reference §19.5): the files are read, each changed as
/// [`afkd_lang::write_wants`] says, and written back. Returns each file written and how many
/// wants it took, in the order of their first want; a file whose text would not change is not
/// written.
///
/// # Errors
///
/// A one-line message naming the first file that could not be read or written.
pub fn update_wants(wants: &[WantEdit]) -> Result<Vec<(PathBuf, usize)>, String> {
    let mut files: Vec<&Path> = Vec::new();
    for want in wants {
        if !files.contains(&want.file.as_path()) {
            files.push(&want.file);
        }
    }
    let mut written = Vec::new();
    for file in files {
        let edits: Vec<WantEdit> = wants
            .iter()
            .filter(|want| want.file == file)
            .cloned()
            .collect();
        let text = std::fs::read_to_string(file)
            .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        let updated = afkd_lang::write_wants(&text, &edits, agents());
        if updated != text {
            std::fs::write(file, updated)
                .map_err(|e| format!("cannot write {}: {e}", file.display()))?;
            written.push((file.to_path_buf(), edits.len()));
        }
    }
    Ok(written)
}

/// [`validate_report_installed`] over the plugins under `root`, the entry file read as
/// `reading` says.
pub(crate) fn validate_from_root(
    path: &Path,
    root: &PluginsRoot,
    reading: Reading<'_>,
) -> (ValidationReport, ProviderRegistry) {
    let (providers, manifest_faults) = ProviderRegistry::from_root(root);
    let (mut report, _, _) = validate_report_as(path, &providers, reading);
    splice_manifest_faults(&mut report, manifest_faults);
    (report, providers)
}

/// Splices the manifest faults ahead of a report's own errors: a broken manifest often
/// explains the config's "no provider for this kind" that follows it.
pub(crate) fn splice_manifest_faults(report: &mut ValidationReport, faults: Vec<Finding>) {
    report.errors.splice(0..0, faults);
}

/// Accumulates the wiring-layer faults of an otherwise-clean [`Config`]: the worker router
/// (first-`Err`), each sandbox policy, and each service's trigger, independently so several
/// surface together.
fn collect_wiring_errors(
    providers: &ProviderRegistry,
    config: &Config,
    path: &Path,
) -> Vec<Finding> {
    let mut errors: Vec<ConfigError> = Vec::new();
    let agents = resolved_agents(config);
    // Construction never spawns.
    let process_groups = ChildProcessGroups::new();
    let roster: Arc<[String]> = service_roster(config).into();

    // A table of its own: validate holds no daemon's, and never calls a worker.
    let imports = ProviderSettings::new(BTreeMap::new());
    if let Err(e) = build_worker_router(providers, &agents, &process_groups, &imports) {
        errors.push(e);
    }
    if let Err(err) = checked_sandbox_registry(config) {
        errors.push(err);
    }
    // Each service independently, so one bad trigger does not mask another.
    for service in &config.services {
        // Never-emitting: each trigger is constructed only to read its faults.
        let ctx = ServiceCtx {
            root: service.root.clone(),
            scratch_root: scratch_root(config, service),
            service_name: service.name.clone(),
            service_roster: Arc::clone(&roster),
            sink: stdio_sink(),
            report: afkd_engine::report::ReportHandle::noop(),
            naming_clock: Arc::new(afkd_engine::logclock::EpochLogClock),
            run_log: None,
            trace_sink: None,
            // Hermetic: a `webhook` here never binds a socket.
            webhook_bind: false,
            // Nothing here claims, so there is nothing to serialize against.
            queue: None,
            // As the run path builds it; nothing here mints a dir under it.
            ephemeral_scratch_root: (!service.persist_runs)
                .then(|| ephemeral_scratch_root(&std::env::temp_dir(), service)),
        };
        match build_trigger(providers, service, &ctx, &process_groups) {
            Ok(built) => {
                // A `@{run:thread}` an agent of a claim-less service could run is a hard
                // fault: a keyless service has no claim.
                if !built.provides_claim {
                    errors.extend(claim_ref_errors(config, service, &service.trigger.kind));
                }
            }
            Err(e) => errors.push(e),
        }
    }

    errors
        .into_iter()
        .map(|error| Finding {
            file: path.to_path_buf(),
            error,
        })
        .collect()
}

/// Builds one service's trigger provider over `ctx`, shared by `validate`'s pass and
/// [`build_service`] so the two cannot drift.
fn build_trigger(
    providers: &ProviderRegistry,
    service: &Service,
    ctx: &ServiceCtx,
    process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let kind = &service.trigger.kind;
    let provision = providers
        .trigger(kind)
        .ok_or_else(|| ConfigError::UnknownKind {
            role: "trigger".to_owned(),
            suggestion: afkd_lang::nearest_keyword(kind, &providers.trigger_kinds())
                .map(str::to_owned),
            kind: kind.clone(),
            line: service.trigger.line,
        })?;
    match provision {
        TriggerProvision::Builtin(factory) => {
            factory(&service.trigger.settings, ctx, process_groups)
        }
        // Constructed without spawning: the child starts at an arming's first poll, so
        // `doctor`, building through here, stays hermetic.
        TriggerProvision::Plugin(decl) => factories::plugin_trigger_factory(
            decl,
            &service.trigger.settings,
            &service_hooks(service),
            ctx,
            process_groups,
        ),
    }
}

/// The keyless-gate join: one `path:line` fault per `@{run:thread}` in a worker
/// setting of an agent a claim-less `service` can run, since it names a unit the service
/// does not have. The reachable agents come from [`crate::reconcile::effective_def`]'s walk,
/// less those only opened a session with (§7.5), and the reference from
/// [`run_ref::mentions_pre_run`], never a raw string scan.
fn claim_ref_errors(config: &Config, service: &Service, kind: &str) -> Vec<ConfigError> {
    let mut refs = ReachableRefs::default();
    let mut seen_workflows = Vec::new();
    let within = Within::service(config, service);
    for body in service.bodies() {
        collect_reachable_refs(body, within, &mut refs, &mut seen_workflows);
    }
    let mut errors = Vec::new();
    for name in &refs.used_agents {
        let Some(agent) = config.agents.iter().find(|a| &a.name == name) else {
            continue;
        };
        collect_claim_refs(&agent.settings, agent, kind, &mut errors);
    }
    errors
}

/// Pushes one [`ConfigError::InvalidSetting`] per `@{run:thread}` atom in `settings`; the
/// error's `kind` is the worker kind, `kind` the trigger's, folded into the message.
fn collect_claim_refs(
    settings: &SettingsTree,
    agent: &Agent,
    kind: &str,
    errors: &mut Vec<ConfigError>,
) {
    for entry in settings.entries() {
        let atoms: &[String] = match &entry.value {
            Some(SettingsValue::Scalar(s)) => std::slice::from_ref(s),
            Some(SettingsValue::List(items)) => items,
            Some(SettingsValue::Nil) | None => &[],
        };
        if atoms.iter().any(|a| run_ref::mentions_pre_run(a)) {
            errors.push(ConfigError::InvalidSetting {
                kind: agent.worker_kind.clone(),
                key: entry.key.clone(),
                line: entry.line,
                problem: format!(
                    "a `Per_Item` session keys the conversation by the claimed unit, \
                     but the `{kind}` trigger claims none — drop `session=Per_Item`, or \
                     use the agent only under a claiming trigger"
                ),
            });
        }
        if let Some(block) = &entry.block {
            collect_claim_refs(block, agent, kind, errors);
        }
    }
}

/// The front half of [`validate`], and of [`doctor`], which also keeps the config it loads: load
/// without emitting and build the services. Hermetic, as [`validate`] says.
fn load_and_build(
    providers: &ProviderRegistry,
    path: impl AsRef<Path>,
) -> Result<Vec<SupervisedService>, ConfigError> {
    let config = configload::strict(path.as_ref(), &providers.plugins, agents())?;
    build_hermetic(providers, &config)
}

/// Builds `config`'s services and drops nothing into the world: no confiner, and throwaway
/// registries, so nothing is taken or called. What `validate` builds, and what a joined
/// daemon tries a configuration with before it runs it.
pub(crate) fn build_hermetic(
    providers: &ProviderRegistry,
    config: &Config,
) -> Result<Vec<SupervisedService>, ConfigError> {
    // Construction never spawns, so no confiner is needed or probed.
    let process_groups = ChildProcessGroups::new();
    build_services(
        providers,
        config,
        &process_groups,
        &ActiveRuns::new(),
        // Throwaway registries: this build constructs and drops, so nothing is taken or
        // called.
        &QueueRegistry::new(),
        &ProviderSettings::new(BTreeMap::new()),
        None,
        None,
        LogFormat::Console,
    )
}

/// Host-readiness diagnosis: `validate` plus a readiness pass, answering "can
/// this host run this config?". Collect-all: every probe runs. A plugin's host requirements
/// come from its manifest as data; its executable is never spawned to ask.
///
/// `ceilings` is what the process answering caps runs with: the daemon's own for `afk
/// @host doctor`, [`MemoryCeilings::undetected`] for a local pass, which cannot tell what
/// the host's daemon can do. Each sandbox's ceiling is judged against it, and the report
/// ends with its `memory` row. `joined` says whether the machine is joined to afkd.sh, which
/// decides whether the services of `instances on({…})` run on it: each does not on a daemon of
/// its own files, which the report says in an `instances` row.
///
/// # Errors
///
/// A config that fails to construct short-circuits through [`ConfigError`] and the host is never
/// probed, since the probe set is undefined until construction succeeds.
pub fn doctor(
    path: impl AsRef<Path>,
    providers: &ProviderRegistry,
    ceilings: &Arc<MemoryCeilings>,
    joined: bool,
) -> Result<ReadinessReport, ConfigError> {
    let config = configload::strict(path.as_ref(), &providers.plugins, agents())?;
    let services = build_hermetic(providers, &config)?;
    let requirements = gather_host_requirements(&services);
    let confiner = probe_confiner();
    // The sandbox rows are judged against the chokepoint's verdict, and an executable
    // probe is capped like any other child.
    let process_groups = ChildProcessGroups::build(None, Arc::clone(ceilings));
    let mut report = probe_host(&requirements, confiner.as_deref(), &process_groups);
    report.findings.extend(instances_findings(&config, joined));
    report.findings.push(memory_finding(ceilings));
    Ok(report)
}

/// One not-ready row for each service of `config` with `instances on({…})`, when the daemon is
/// not `joined`: `on` places copies by the machine's name in its organization, which a daemon of
/// its own files has none of, so it runs none of them. Each row is labelled `instances` and
/// targeted at the service as it is written. No row on a joined daemon, nor for any other form.
fn instances_findings(config: &Config, joined: bool) -> Vec<ProbeFinding> {
    if joined {
        return Vec::new();
    }
    config
        .services
        .iter()
        .filter(|service| !service.on.is_empty())
        .map(|service| ProbeFinding {
            label: "instances".to_owned(),
            target: Some(
                instance_base(&service.name)
                    .unwrap_or(&service.name)
                    .to_owned(),
            ),
            outcome: ProbeOutcome::NotReady,
            reason: "on places copies by the machine's name on afkd.sh, and this daemon is not \
                     joined, so it runs none of them"
                .to_owned(),
        })
        .collect()
}

/// Collects every built node's stored host requirements, de-duplicated so a probe runs
/// once. A pure walk naming no construct by kind; a built-in trigger contributes nothing,
/// a plugin trigger whatever its manifest declares.
fn gather_host_requirements(services: &[SupervisedService]) -> Vec<HostRequirement> {
    let mut requirements: Vec<HostRequirement> = Vec::new();
    for service in services {
        for req in &service.host_requirements {
            if !requirements.contains(req) {
                requirements.push(req.clone());
            }
        }
    }
    requirements
}

/// The backend the sandbox probe dry-runs against, by the same selection `run` makes, so
/// `doctor` surfaces the fail-closed condition ahead of time.
fn probe_confiner() -> Option<Box<dyn Confiner>> {
    if bwrap_available() {
        Some(confinement::bwrap_confiner())
    } else {
        None
    }
}

/// One descriptive line the run mode prints for a configured service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceDescription {
    /// The service's name.
    pub name: String,
    /// The service's trigger kind.
    pub trigger_kind: String,
    /// The working location the service runs in.
    pub working_location: PathBuf,
}

/// Iterates the configured services as descriptive lines, in configuration order.
pub fn service_plan(config: &Config) -> impl Iterator<Item = ServiceDescription> + '_ {
    config.services.iter().map(|svc| ServiceDescription {
        name: svc.name.clone(),
        trigger_kind: svc.trigger.kind.clone(),
        working_location: svc.root.clone(),
    })
}

/// What the run mode should do for a loaded configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunPlan {
    /// No runnable service is configured: the run mode refuses (a failure).
    NoService,
    /// Services to describe.
    Describe(Vec<ServiceDescription>),
}

/// Decides the run-mode plan: refuses when no service is configured.
#[must_use]
pub fn plan_run(config: &Config) -> RunPlan {
    let services: Vec<ServiceDescription> = service_plan(config).collect();
    if services.is_empty() {
        RunPlan::NoService
    } else {
        RunPlan::Describe(services)
    }
}

/// A per-service log-sink factory in place of the console default. No caller passes `Some`
/// since the in-process front-end went.
pub(crate) type SinkFor<'a> = &'a dyn Fn(&str) -> Arc<dyn afkd_engine::log::LogSink>;

/// How afkd renders each of its own log lines (`--log-format`): a headless run's service
/// lines, and a script run's narration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogFormat {
    /// The console stream `yymmdd hh:mm:ss.sss [service] [TAG] msg` (the default).
    #[default]
    Console,
    /// One JSON object per line, for journald/Loki, on stdout for a headless run and on
    /// stderr for a script; `[service]` becomes a field.
    Json,
}

/// The first-build outcome: the chokepoint and services, kept so [`run_headless`] can
/// retain a recipe map for cold reload, or a fail-closed refusal.
pub(crate) enum FirstBuild {
    /// The chokepoint and the services were built.
    Ready {
        /// The process-group chokepoint, the same Arc a cold reload builds against and a
        /// forced `kill_all` runs on, so reloaded children never outlive a `Q`.
        process_groups: Arc<ChildProcessGroups>,
        /// The service → active-run registry the supervisor's Force arm reads to SIGKILL a
        /// wedged child: one mint point, so the write and read sides share it.
        active_runs: Arc<ActiveRuns>,
        /// The queue registry every service resolves its lane from, shared with every cold
        /// reload: a second registry would run two generations on one lane.
        queues: Arc<QueueRegistry>,
        /// The providers' settings table per-call children are sent, shared with every
        /// cold reload; an applied reload swaps what it holds.
        provider_settings: Arc<ProviderSettings>,
        /// The constructed services (one supervised loop per service).
        services: Vec<SupervisedService>,
    },
    /// A declared sandbox cannot be honored on this host.
    Refused(String),
}

/// Builds `config`'s services through a chokepoint confined by `confiner`, the start-up core
/// of [`run_headless`], factored so reload retention and start-up cannot drift. A daemon
/// running its files passes [`select_confiner`] of `config`; a joined one passes
/// [`joined_confiner`], since the configurations it runs arrive later. The chokepoint caps every
/// child with `ceilings`, the verdict detected at start.
pub(crate) fn build_first(
    providers: &ProviderRegistry,
    config: &Config,
    confiner: ConfinerSelection,
    sink_for: Option<SinkFor<'_>>,
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
    format: LogFormat,
    ceilings: Arc<MemoryCeilings>,
) -> Result<FirstBuild, ConfigError> {
    let process_groups = match confiner {
        ConfinerSelection::Unconfined => ChildProcessGroups::build(None, ceilings),
        // One stateless confiner serves every policy-carrying spawn.
        ConfinerSelection::Confiner(confiner) => {
            ChildProcessGroups::build(Some(confiner), ceilings)
        }
        ConfinerSelection::Refused(why) => return Ok(FirstBuild::Refused(why.message())),
    };
    // One production mint point, as for the chokepoint.
    let active_runs = ActiveRuns::new();
    // One lane per name for the whole process, boot and every reload alike.
    let queues = QueueRegistry::new();
    let provider_settings = ProviderSettings::with_imports(
        factories::provider_settings(providers, config),
        factories::plugin_imports(config),
    );
    let services = build_services(
        providers,
        config,
        &process_groups,
        &active_runs,
        &queues,
        &provider_settings,
        sink_for,
        reporter,
        format,
    )?;
    // At the apply point, not inside `build_services`: a refused reload must not move a
    // live lane.
    queues.apply_capacity(&config.queues);
    Ok(FirstBuild::Ready {
        process_groups,
        active_runs,
        queues,
        provider_settings,
        services,
    })
}

/// The outcome of a cold-reload build: the new config and its services, or a refusal the
/// daemon narrates while the last-good config stays untouched.
pub(crate) enum ReloadBuild {
    /// The reload loaded and constructed.
    Ready {
        /// The new config-of-record, boxed so `ReloadBuild` is not sized to it.
        config: Box<Config>,
        /// The services, built against the retained chokepoint.
        services: Vec<SupervisedService>,
    },
    /// The reload cannot be honored; nothing running is touched.
    Refused(String),
}

/// The refusal when a reload newly needs confinement the running chokepoint lacks: the
/// confiner is baked in at construction, so rather than half-apply (every run failing
/// closed at spawn), the reload fails closed now.
const RELOAD_NEEDS_CONFINER: &str =
    "this reload now requires jail confinement, but afkd was started without a \
     confiner installed; restart afkd to adopt it (a confiner cannot be hot-swapped \
     onto a running supervisor - keeping the previous configuration)";

/// Builds a cold reload: loads the config at `path` and builds it as [`build_reload_config`]
/// does.
#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "one argument per daemon-wide registry the built services share"
)]
pub(crate) fn build_reload(
    providers: &ProviderRegistry,
    path: impl AsRef<Path>,
    process_groups: &Arc<ChildProcessGroups>,
    active_runs: &Arc<ActiveRuns>,
    queues: &Arc<QueueRegistry>,
    provider_settings: &Arc<ProviderSettings>,
    sink_for: Option<SinkFor<'_>>,
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
    format: LogFormat,
) -> Result<ReloadBuild, ConfigError> {
    let config = configload::strict(path.as_ref(), &providers.plugins, agents())?;
    build_reload_config(
        providers,
        config,
        process_groups,
        active_runs,
        queues,
        provider_settings,
        sink_for,
        reporter,
        format,
    )
}

/// Builds a cold reload of `config`: reconciles its confinement need against the running
/// chokepoint, and builds through the start-up path against the retained `process_groups`,
/// `active_runs` and `queues`: a reloaded service must spawn where `kill_all` reaches,
/// registers where Force reads, and share its lanes, or it would survive a `Q`, dodge a
/// force-stop, or overlap the service it must not. The reload's provider settings are written
/// into the retained table only once applied.
#[expect(
    clippy::too_many_arguments,
    reason = "one argument per daemon-wide registry the built services share"
)]
pub(crate) fn build_reload_config(
    providers: &ProviderRegistry,
    config: Config,
    process_groups: &Arc<ChildProcessGroups>,
    active_runs: &Arc<ActiveRuns>,
    queues: &Arc<QueueRegistry>,
    provider_settings: &Arc<ProviderSettings>,
    sink_for: Option<SinkFor<'_>>,
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
    format: LogFormat,
) -> Result<ReloadBuild, ConfigError> {
    if let Some(why) = confinement_fault(select_confiner(&config), process_groups.has_confiner()) {
        return Ok(ReloadBuild::Refused(why));
    }
    let services = build_services(
        providers,
        &config,
        process_groups,
        active_runs,
        queues,
        provider_settings,
        sink_for,
        reporter,
        format,
    )?;
    Ok(ReloadBuild::Ready {
        config: Box::new(config),
        services,
    })
}

/// Why a config whose confinement `selection` decided cannot be reloaded onto a running
/// chokepoint that `has_confiner` or not, or `None` when it can: a declared sandbox with no
/// backend, or one the chokepoint was built without, since a confiner cannot be hot-swapped.
pub(crate) fn confinement_fault(
    selection: ConfinerSelection,
    has_confiner: bool,
) -> Option<String> {
    match selection {
        ConfinerSelection::Refused(why) => Some(why.message()),
        // Refuse rather than half-apply: a confiner cannot be hot-swapped.
        ConfinerSelection::Confiner(_) if !has_confiner => Some(RELOAD_NEEDS_CONFINER.to_owned()),
        // An empty policy composes to identity on any chokepoint.
        ConfinerSelection::Unconfined | ConfinerSelection::Confiner(_) => None,
    }
}

/// Every defined agent, an empty `worker_kind` defaulted to [`DEFAULT_WORKER_KIND`], so
/// the core stores no vendor default.
fn resolved_agents(config: &Config) -> Vec<Agent> {
    let mut agents = config.agents.clone();
    for agent in &mut agents {
        if agent.worker_kind.is_empty() {
            DEFAULT_WORKER_KIND.clone_into(&mut agent.worker_kind);
        }
    }
    agents
}

/// Assembles one [`SupervisedService`] per service in `config`, validating every agent and
/// trigger through its provider.
#[expect(
    clippy::too_many_arguments,
    reason = "one argument per daemon-wide registry the built services share"
)]
fn build_services(
    providers: &ProviderRegistry,
    config: &Config,
    process_groups: &Arc<ChildProcessGroups>,
    active_runs: &Arc<ActiveRuns>,
    queues: &Arc<QueueRegistry>,
    provider_settings: &Arc<ProviderSettings>,
    sink_for: Option<SinkFor<'_>>,
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
    format: LogFormat,
) -> Result<Vec<SupervisedService>, ConfigError> {
    build_selected(
        providers,
        config,
        None,
        process_groups,
        active_runs,
        queues,
        provider_settings,
        sink_for,
        reporter,
        format,
    )
}

/// [`build_services`] narrowed to the one service `only` names (a pool's mint),
/// so a mint does not re-run every other trigger factory. `config` stays the config of
/// record, so the roster and the console column width still see the whole daemon.
#[expect(
    clippy::too_many_arguments,
    reason = "one argument per daemon-wide registry the built services share"
)]
fn build_selected(
    providers: &ProviderRegistry,
    config: &Config,
    only: Option<&str>,
    process_groups: &Arc<ChildProcessGroups>,
    active_runs: &Arc<ActiveRuns>,
    queues: &Arc<QueueRegistry>,
    provider_settings: &Arc<ProviderSettings>,
    sink_for: Option<SinkFor<'_>>,
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
    format: LogFormat,
) -> Result<Vec<SupervisedService>, ConfigError> {
    let agents = resolved_agents(config);
    // The router's host requirements are config-wide.
    let (router, worker_requirements) =
        build_worker_router(providers, &agents, process_groups, provider_settings)?;

    // Built once, not per service.
    let registry = checked_sandbox_registry(config)?;

    let name_width = name_width(config);

    // Read-only at build time, so hermeticity holds.
    let fs = afkd_system::RealFileSystem;
    let shared = ConfigWiring {
        providers,
        config,
        agents: &agents,
        router: &router,
        worker_requirements: &worker_requirements,
        registry: &registry,
        process_groups,
        active_runs,
        queues,
        provider_settings,
        fs: &fs,
        name_width,
        roster: service_roster(config).into(),
        sink_for,
        reporter,
        format,
        // The one place the real system log clock is named.
        stamp_clock: Arc::new(SystemLogClock::new()),
    };
    let mut services = Vec::with_capacity(config.services.len());
    for service in config
        .services
        .iter()
        .filter(|s| only.is_none_or(|n| s.name == n))
    {
        services.push(build_service(&shared, service)?);
    }
    Ok(services)
}

/// The config-wide wiring `build_services` assembles once and every [`build_service`]
/// call reads.
struct ConfigWiring<'a> {
    providers: &'a ProviderRegistry,
    config: &'a Config,
    agents: &'a [Agent],
    router: &'a Arc<dyn Worker + Send + Sync>,
    worker_requirements: &'a [HostRequirement],
    registry: &'a [(String, SandboxPolicy)],
    process_groups: &'a Arc<ChildProcessGroups>,
    /// The service → active-run registry every runner registers into, the same Arc the
    /// supervisor's Force arm reads.
    active_runs: &'a Arc<ActiveRuns>,
    /// The `queue NAME` registry, the same Arc across boot and every reload, keyed on the
    /// resolved canonical name.
    queues: &'a Arc<QueueRegistry>,
    /// The providers' settings table, the same Arc across boot, every reload and every
    /// mint.
    provider_settings: &'a Arc<ProviderSettings>,
    /// The filesystem the build reads skill manifests through, read-only.
    fs: &'a dyn afkd_engine::filesystem::FileSystem,
    /// The column the `[name]` console labels align to.
    name_width: usize,
    /// The daemon's [`service_roster`], computed once for the whole build.
    roster: Arc<[String]>,
    /// The per-service log-sink factory; no caller passes one (see [`SinkFor`]).
    sink_for: Option<SinkFor<'a>>,
    /// The run observer: `Some` mints each trigger a report handle bound to the same
    /// reporter the supervisor binds, so its diagnostics land on the right card; `None`
    /// on the hermetic build.
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
    /// The headless log format; inert on the hermetic build, which never emits.
    format: LogFormat,
    /// The civil-time clock every log sink stamps against, built once over the real
    /// [`SystemLogClock`].
    stamp_clock: Arc<dyn afkd_engine::logclock::LogClock>,
}

/// The width the `[service-name]` console labels align to: the longest name in the whole
/// config, even when [`build_selected`] builds one copy, so a mint lines up with its
/// siblings.
fn name_width(config: &Config) -> usize {
    config
        .services
        .iter()
        .map(|s| s.name.len())
        .max()
        .unwrap_or(0)
}

/// The line prefix: empty where the name travels out of band (the JSON stream), else the
/// `[service]` label padded to the config-wide `width`.
fn service_prefix(drop_service_label: bool, name: &str, width: usize) -> LinePrefix {
    if drop_service_label {
        LinePrefix::empty()
    } else {
        LinePrefix::aligned(name, width)
    }
}

/// Where a run's verbatim child output goes (the agent stream, the `run_cmd` drains): by
/// hand on a terminal, the whole tee, so it still prints; under a daemon, the tee's
/// file-only half, keeping the firehose out of the journal. `run.log` is complete either
/// way. Pure, so the tty gate is testable.
fn child_output_sink(
    tee: &Arc<afkd_engine::log::RunFileTee>,
    to_stdout: bool,
) -> Arc<dyn afkd_engine::log::LogSink> {
    if to_stdout {
        Arc::clone(tee) as Arc<dyn afkd_engine::log::LogSink>
    } else {
        tee.file_sink()
    }
}

/// Builds one supervised service: its trigger provider wrapped in a [`ServiceRunner`] over
/// the shared router.
fn build_service(
    shared: &ConfigWiring<'_>,
    service: &Service,
) -> Result<SupervisedService, ConfigError> {
    let ConfigWiring {
        providers,
        config,
        agents,
        router,
        worker_requirements,
        registry,
        process_groups,
        active_runs,
        queues,
        provider_settings,
        fs,
        name_width,
        roster,
        sink_for,
        reporter,
        format,
        stamp_clock,
    } = shared;
    // The service's log sink, minted once so the trigger, the command runner and the
    // supervisor's fault path share one seam. No caller passes `sink_for` (see `SinkFor`).
    // `running` (a reporter is bound) is the run-vs-hermetic signal: it drives webhook
    // binding and the run-log tee, not the surface.
    let tui = sink_for.is_some();
    let running = reporter.is_some();
    let json = !tui && matches!(format, LogFormat::Json);
    let drop_service_label = tui || json;
    // Every supervised run writes its `run.log` whatever the surface; the hermetic build
    // runs tee-less.
    let (sink, run_log): (
        Arc<dyn afkd_engine::log::LogSink>,
        Option<Arc<afkd_engine::log::RunFileTee>>,
    ) = if let Some(make) = sink_for {
        let tee = Arc::new(afkd_engine::log::RunFileTee::new(
            Arc::clone(stamp_clock),
            make(&service.name),
        ));
        (
            Arc::clone(&tee) as Arc<dyn afkd_engine::log::LogSink>,
            Some(tee),
        )
    } else {
        // JSON carries its own `ts`, so no outer `StampingSink`. The broadcast tap sits
        // above the stamping, so the wire line carries no console date: the client stamps
        // its own. Without a daemon registry the tap is a pass-through.
        let base: Arc<dyn afkd_engine::log::LogSink> = match format {
            LogFormat::Json => Arc::new(afkd_engine::log::JsonSink::new(
                &service.name,
                Arc::clone(stamp_clock),
            )),
            LogFormat::Console => Arc::new(afkd_engine::log::StampingSink::new(
                Arc::clone(stamp_clock),
                stdio_sink(),
            )),
        };
        let tapped = host::tap_log_broadcast(&service.name, base);
        // The tap sees the raw `[name]` line first, then the base renders, then the
        // tee's own `StampingSink` writes the stamped copy to `run.log`.
        if running {
            let tee = Arc::new(afkd_engine::log::RunFileTee::new(
                Arc::clone(stamp_clock),
                tapped,
            ));
            (
                Arc::clone(&tee) as Arc<dyn afkd_engine::log::LogSink>,
                Some(tee),
            )
        } else {
            (tapped, None)
        }
    };

    // afkd's own records keep riding `sink`; the child output goes where
    // `child_output_sink` decides. The tee-less hermetic build reuses `sink`. A real run's two
    // are tapped, so a joined machine's feed keeps the end of each run's output.
    let child_sink: Arc<dyn afkd_engine::log::LogSink> = match &run_log {
        Some(tee) => {
            let to_stdout = std::io::stdout().is_terminal();
            let base = child_output_sink(tee, to_stdout);
            let base = if to_stdout {
                // By hand: the whole tee, with no daemon registry to fan to.
                base
            } else {
                // Tapped so an attached client gets each child line tagged with its node,
                // while the file half still keeps it off the journal.
                host::tap_log_broadcast(&service.name, base)
            };
            cloud::feed::tap_log(&service.name, base)
        }
        None => Arc::clone(&sink),
    };
    let sink = match &run_log {
        Some(_) => cloud::feed::tap_log(&service.name, sink),
        None => sink,
    };

    // Gated exactly as `run.log`: a real run mints a `JsonlTraceSink` and a per-service
    // handle (one monotonic id source across `in_parallel` clones), stamped from the same
    // clock as the tee so a node and its transcript lines read one instant.
    let (trace_sink, trace) = match &run_log {
        Some(_) => {
            let sink = Arc::new(afkd_engine::log::JsonlTraceSink::new());
            // The broadcast forwards to the file sink first, so `trace.jsonl` is unchanged, and
            // a joined machine's feed is handed each event after both.
            let handle_sink = cloud::feed::tap_trace(
                &service.name,
                host::tap_trace_broadcast(
                    &service.name,
                    Arc::clone(&sink) as Arc<dyn afkd_engine::trace::TraceSink>,
                ),
            );
            let handle = TraceHandle::new(handle_sink, &service.name, Arc::clone(stamp_clock));
            (Some(sink), handle)
        }
        None => (None, TraceHandle::noop()),
    };

    // Bound to the same reporter the supervisor binds, so trigger diagnostics land on the
    // right card without double-counting runs.
    let report = match reporter {
        Some(r) => afkd_engine::report::ReportHandle::new(Arc::clone(r), &service.name),
        None => afkd_engine::report::ReportHandle::noop(),
    };

    // Resolved before the trigger is built: the engine is handed a lane, never a name.
    // Keyed on the canonical name alone, so spellings and levels share one slot, and the
    // retained registry hands a reload that same slot. A service's copies are one member of
    // the lane, so they spend one share.
    let member = instance_base(&service.name).unwrap_or(&service.name);
    let queue = service.queue.as_ref().map(|lane| {
        Lane::new(
            queues.slot(&lane.name),
            member,
            Place::new(lane.priority, lane.weight),
        )
    });

    let ctx = ServiceCtx {
        root: service.root.clone(),
        scratch_root: scratch_root(config, service),
        service_name: service.name.clone(),
        service_roster: Arc::clone(roster),
        sink: Arc::clone(&sink),
        report,
        // The shared stamp clock and the run path's tee; `None` only on the hermetic build.
        naming_clock: Arc::clone(stamp_clock),
        run_log: run_log.clone(),
        // The same sink the trace handle fans to and the keyless runner arms: only one
        // seam runs per service.
        trace_sink: trace_sink.clone(),
        // Only an actual run binds the webhook server.
        webhook_bind: running,
        // For the claim-bearing triggers, which hold it across poll and claim.
        queue: queue.clone(),
        // The same temp base the keyless runner gets, so both put a live run in one place.
        ephemeral_scratch_root: (!service.persist_runs)
            .then(|| ephemeral_scratch_root(&std::env::temp_dir(), service)),
    };
    let built = build_trigger(providers, service, &ctx, process_groups)?;

    // One `Confinable` requirement per distinct sandbox policy this service's reachable
    // bodies apply; `doctor` reads it, the supervisor ignores it.
    let mut host_requirements: Vec<HostRequirement> = worker_requirements.to_vec();
    for (name, stack) in confinable_stacks(config, service, registry) {
        let req = HostRequirement::Confinable { name, stack };
        if !host_requirements.contains(&req) {
            host_requirements.push(req);
        }
    }

    // Per service, since its search roots depend on `service.root`.
    let skill_prep = skill_prep_for(service, providers);

    // One `Skill` requirement per declared name, iterating `skills` rather than
    // `resolve`, which drops the unresolvable names this exists to catch. I/O-free.
    for agent in *agents {
        for skill in &agent.skills {
            // The two physical roots coincide when `work_dir` is afkd's config directory,
            // so dedupe to name each tier once.
            let mut candidates: Vec<PathBuf> = Vec::new();
            for dir in skill_prep.candidate_dirs(skill) {
                let manifest = afkd_engine::skills::SkillPrep::manifest_in(&dir);
                if !candidates.contains(&manifest) {
                    candidates.push(manifest);
                }
            }
            let req = HostRequirement::Skill {
                name: skill.clone(),
                candidates,
            };
            if !host_requirements.contains(&req) {
                host_requirements.push(req);
            }
        }
    }

    // Each resolved skill's `requires-executables` as an `Executable` probe, deduped by
    // program. Read-only, so the hermetic build stays hermetic; a malformed manifest maps
    // onto `InvalidSetting`.
    for agent in *agents {
        for resolved in skill_prep.resolve(&agent.skills, *fs) {
            // Through the directory it resolved to, so a shadowing copy's needs win.
            let programs = resolved.executables(*fs).map_err(|err| {
                let problem = format!("{} ({})", err.problem(), err.dir().display());
                ConfigError::InvalidSetting {
                    kind: "skill".to_owned(),
                    key: SKILL_REQUIRES_EXECUTABLES_KEY.to_owned(),
                    line: 0,
                    problem,
                }
            })?;
            for program in programs {
                let already = host_requirements.iter().any(|r| {
                    matches!(r, HostRequirement::Executable { program: p, .. } if *p == program)
                });
                if !already {
                    host_requirements.push(HostRequirement::Executable {
                        program,
                        probe_args: vec![SKILL_PROBE_ARG.to_owned()],
                    });
                }
            }
        }
    }

    // The `[source]` tag of an output line is appended after this prefix either way.
    let prefix = service_prefix(drop_service_label, &service.name, *name_width);

    // The agent's raw lines, the ones it wrote that are not events, on the child-output sink,
    // byte-aligned with the `run_cmd` drains.
    let captured_output = Some(afkd_engine::log::CapturedOutput {
        sink: Arc::clone(&child_sink),
        prefix: Arc::from(prefix.as_bytes()),
        // The interpreter stamps each `run_agent`'s own node onto the clone it hands over.
        node: None,
    });

    // The narration channel, built unconditionally like `captured_output`, so the tree of
    // each run's steps, indented under its stamp and service label, reaches the console,
    // `run.log` and every client alike.
    let narration = afkd_engine::narrate::Narration {
        sink: Arc::clone(&sink),
        prefix: Arc::from(prefix.as_bytes()),
        level: afkd_engine::narrate::Level::Every,
        width: DAEMON_NARRATION_WIDTH,
    };

    // The service's program: its bodies and the registries its code resolves against.
    let def = ServiceDef {
        on_trigger: wrap_service_sandbox(service.sandbox.as_deref(), service.on_trigger.as_ref()),
        workflows: config.workflows.clone(),
        agents: agents.to_vec(),
        env: service.env.clone(),
    };

    let scratch = if built.prepares_scratch {
        ScratchPolicy::CallerPrepared
    } else {
        // The keyless path: `built.manual` makes the naming layer emit `-m`.
        ScratchPolicy::PerRunSubdir {
            manual: built.manual,
        }
    };
    let runner = ServiceRunner::new(
        Arc::clone(router),
        Arc::clone(process_groups),
        &service.root,
        def,
        scratch,
        prefix,
    )
    .with_sandboxes(registry.to_vec())
    // Built once above, shared with the executable collection.
    .with_skill_prep(skill_prep)
    // The same registry boot and every accepted reload apply capacities to, so a reset
    // restores the latest declared one.
    .with_queues(Arc::clone(queues))
    // The lane every run holds, so a `with queue(…)` on it goes straight through.
    .with_lane(queue.clone())
    // The plugins root is the wiring's knowledge, not the engine's. Spawns nothing until
    // such a call runs.
    .with_plugin_calls(Arc::new(
        afkd_plugin_host::plugincall::PluginCallAdapter::new(
            &providers.plugins,
            Arc::clone(provider_settings),
            Arc::clone(process_groups),
        ),
    ))
    // With `false`, a successful keyless run deletes its own run dir; a faulted one stays.
    .with_persist_runs(service.persist_runs)
    // …and an opted-out keyless service mints its live scratch under the temp dir, so
    // `<state dir>/runs/<service>/` is never created for it. A `CallerPrepared` plugin
    // trigger does both itself, through the same functions.
    .with_ephemeral_scratch_root(
        (!service.persist_runs && !built.prepares_scratch)
            .then(|| ephemeral_scratch_root(&std::env::temp_dir(), service)),
    );

    // The base `init`/`cleanup` derive from, built as the trigger's is; unsandboxed.
    let lifecycle_base = RunContext::new(
        service.root.clone(),
        scratch_root(config, service),
        RunToken::new(format!("{}-lifecycle", service.name)),
    );

    // One sink per service, shared with the supervisor fault path and the trigger.
    let runner = runner
        .with_sink(Arc::clone(&sink))
        // The verbatim drains, off the journal under a daemon; the tree of steps keeps
        // riding `sink`.
        .with_output_sink(Arc::clone(&child_sink))
        // So an agent's raw lines are not lost.
        .with_worker_capture(captured_output)
        // One stamped sink for every step line of every run.
        .with_narration(Some(narration))
        // Two services sharing a `work_dir` in the same second mint the same run token
        // (Interval/Manual are not service-qualified), so the worktree branch and dir are
        // qualified by service name. Boot and reload both build here.
        .with_worktree_namespace(&service.name)
        // The same clock the sink stamps with, so a run's dir name and its log stamps read
        // one instant.
        .with_naming_clock(Arc::clone(stamp_clock))
        .with_run_log(run_log)
        // Opened lazily on the first node, beside `run.log`.
        .with_trace_sink(trace_sink)
        // So a force-stop can SIGKILL a wedged service's in-flight child group.
        .with_active_runs(Arc::clone(active_runs))
        // Every secret a plugin struct's field holds at load, masked in each run from its start.
        .with_secrets(config.secrets.clone())
        // The body of every jail, a service's own included, runs in a confined child process,
        // its own spawns confined with the daemon's `bwrap`.
        .with_process_jails(bwrap_path());

    Ok(SupervisedService {
        name: service.name.clone(),
        // Data from `Config::under`, never read out of the name: a package path holds `/` too.
        configuration: service.configuration.clone(),
        // Read only at boot.
        autostart: service.autostart,
        // Unlike `autostart`, it outlives boot.
        stop_on_error: service.stop_on_error,
        // `On_Fail` keeps only failures, so a graceful quit reads this service's last run
        // from memory instead.
        keeps_runs: service.persist_runs,
        trigger: built.trigger,
        runner: Arc::new(runner),
        clock: Arc::new(SystemClock),
        init: wrap_service_sandbox(service.sandbox.as_deref(), service.init.as_ref()),
        cleanup: wrap_service_sandbox(service.sandbox.as_deref(), service.cleanup.as_ref()),
        on_fail: service_on_fail(service, providers),
        lifecycle_base,
        host_requirements,
        sink,
        // The no-op handle on the hermetic build.
        trace,
        // Every run is gated on it; `init`/`cleanup` pass through. A claim-bearing
        // trigger already holds it, so the acquire beneath is a re-entrant no-op.
        queue,
    })
}

/// Desugars the service-level `jail NAME` for one slot: the code confined to `name` as
/// its outermost scope, so an inner `jailed` block still only narrows. The one place the
/// property becomes runtime confinement.
fn wrap_service_sandbox(sandbox: Option<&str>, code: Option<&Arc<ir::Code>>) -> Body {
    Body::new(code.cloned()).confined(sandbox)
}

/// `service`'s trigger hooks, each named by its slot and confined as `init` is.
fn service_hooks(service: &Service) -> Vec<(String, Body)> {
    service
        .hooks
        .iter()
        .map(|hook| {
            let body = wrap_service_sandbox(service.sandbox.as_deref(), hook.body.as_ref());
            (hook.name.clone(), body)
        })
        .collect()
}

/// `service`'s own `on_fail`, confined as `init` is, for the supervisor to run after each
/// run that faults. Only a compiled-in kind has it here: a plugin kind's spine runs it, as
/// its own `on_fail` or the service's, through [`service_hooks`].
fn service_on_fail(service: &Service, providers: &ProviderRegistry) -> Body {
    if !matches!(
        providers.trigger(&service.trigger.kind),
        Some(TriggerProvision::Builtin(_))
    ) {
        return Body::default();
    }
    service
        .hooks
        .iter()
        .find(|hook| hook.name == "on_fail")
        .map_or_default(|hook| wrap_service_sandbox(service.sandbox.as_deref(), hook.body.as_ref()))
}

/// The central base every service's run tree hangs under: an explicit `runs_dir`
/// verbatim, else `<state dir>/runs`, else, with no anchor at all, the project-relative
/// `service_root/.afkd/runs`. Pure; the env read is [`scratch_root`]'s.
fn runs_base(config: &Config, state: Option<&Path>, service_root: &Path) -> PathBuf {
    if let Some(setting) = &config.runs_dir {
        PathBuf::from(&setting.value)
    } else if let Some(state) = state {
        state.join(paths::RUNS_LEAF)
    } else {
        service_root.join(PROJECT_RUNS_SUBDIR)
    }
}

/// The per-service scratch root `<runs-base>/<service>`, where a finished run's dir
/// persists to be inspected. A `persist_runs false` service mints live scratch under
/// [`ephemeral_scratch_root`] and relocates its faulted runs here.
fn scratch_root(config: &Config, service: &Service) -> PathBuf {
    runs_base(config, paths::state_dir().as_deref(), &service.root)
        .join(name_segment(&service.name))
}

/// Every service this daemon runs, instance suffixes stripped and de-duplicated in config
/// order, so a pool is one service. A tracker plugin's park owner marker naming a service
/// absent from it is orphaned, and its card falls free.
fn service_roster(config: &Config) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    config
        .services
        .iter()
        .map(|service| instance_base(&service.name).unwrap_or(&service.name))
        .filter(|base| seen.insert(*base))
        .map(str::to_owned)
        .collect()
}

/// The ephemeral scratch base a `persist_runs false` service's runs are minted under,
/// `<temp>/afkd/runs/<service>`, so its live scratch rides tmpfs. `runs_dir` does not enter:
/// it repoints the persistent base. `temp` is a parameter, so this is testable.
fn ephemeral_scratch_root(temp: &Path, service: &Service) -> PathBuf {
    ephemeral_runs_base(temp).join(name_segment(&service.name))
}

/// The skill-preparation config `service`'s runs stage skills with: [`skill_prep_at`] its
/// root.
fn skill_prep_for(
    service: &Service,
    providers: &ProviderRegistry,
) -> afkd_engine::skills::SkillPrep {
    skill_prep_at(&service.root, providers)
}

/// Assembles the skill-preparation config the engine resolves and stages skills with, in
/// precedence order: `<root>/.afkd/skills`, `<config dir>/skills`, each installed plugin's
/// `skills` (as `<plugin>/<skill>`). An earlier root shadows a later; an absent one is
/// skipped. The staging-subdir map reads each worker provider's
/// declaration, so a kind with no skills concept stages nothing.
fn skill_prep_at(root: &Path, providers: &ProviderRegistry) -> afkd_engine::skills::SkillPrep {
    let mut roots: Vec<PathBuf> = vec![root.join(PROJECT_SKILLS_SUBDIR)];
    if let Some(config_dir) = paths::config_dir() {
        // Anchor-derived, so omitted with no anchor.
        roots.push(config_dir.join(SKILLS_SUBDIR_LEAF));
    }
    let mut staging_subdirs: HashMap<String, PathBuf> = HashMap::new();
    staging_subdirs.insert(
        afkd_claude::WORKER_KIND.to_owned(),
        afkd_claude::skill_staging_subdir().to_path_buf(),
    );
    staging_subdirs.insert(
        afkd_codex::WORKER_KIND.to_owned(),
        afkd_codex::skill_staging_subdir().to_path_buf(),
    );
    // The app owns the plugins root; the engine stays blind to it.
    afkd_engine::skills::SkillPrep::new(roots, staging_subdirs)
        .with_plugin_roots(providers.plugins.skill_roots())
}

/// The [`sandbox_registry`] for `config`, after a hermetic check of every defined policy,
/// so a malformed one fails here with a source line, not at first spawn.
fn checked_sandbox_registry(config: &Config) -> Result<Vec<(String, SandboxPolicy)>, ConfigError> {
    let registry = sandbox_registry(&config.sandboxes);
    let all_stack = SandboxStack(registry.iter().map(|(_, p)| p.clone()).collect());
    afkd_sandbox::validate(&all_stack).map_err(|err| ConfigError::InvalidSetting {
        kind: "jail".to_owned(),
        key: "jail".to_owned(),
        line: err.line(),
        problem: err.message().to_owned(),
    })?;
    Ok(registry)
}

/// The name → opaque policy registry `in_sandbox NAME` resolves against, key-blind: the
/// `afkd-sandbox` algebra interprets the keys when the chokepoint composes the stack.
pub(crate) fn sandbox_registry(sandboxes: &[Sandbox]) -> Vec<(String, SandboxPolicy)> {
    sandboxes
        .iter()
        .map(|s| (s.name.clone(), SandboxPolicy::new(s.policy.clone())))
        .collect()
}

/// The distinct sandbox stacks a `service` actually applies, each paired with its policy
/// name, for `doctor`'s readiness probes. Walks every sandbox a body or reached proc names,
/// not only a service's `jail` setting: a `jailed NAME` block in a proc it calls confines
/// too, and confinement selection fails open on an under-report.
pub(crate) fn confinable_stacks(
    config: &Config,
    service: &Service,
    registry: &[(String, SandboxPolicy)],
) -> Vec<(String, SandboxStack)> {
    let mut names: Vec<String> = Vec::new();
    let mut refs = ReachableRefs::default();
    let mut seen_workflows = Vec::new();
    let within = Within::service(config, service);
    // A service confined only via the property still applies the policy, so fold it in.
    // The built-in jail `unconfined` is no definition and confines nothing (§8.3).
    if let Some(name) = service
        .sandbox
        .as_ref()
        .filter(|name| *name != afkd_lang::UNCONFINED)
    {
        names.push(within.named(name));
    }
    for body in service.bodies() {
        collect_reachable_refs(body, within, &mut refs, &mut seen_workflows);
    }
    for name in refs.sandboxes {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
        .into_iter()
        .filter_map(|name| {
            registry
                .iter()
                .find(|(n, _)| n == &name)
                .map(|(_, policy)| (name, SandboxStack(vec![policy.clone()])))
        })
        .collect()
}

/// Whether a `service` applies any sandbox: the one reachability fact confiner selection
/// and `doctor` share. Undefined names do not count. Takes the prebuilt registry so the
/// caller builds it once.
pub(crate) fn uses_in_sandbox(
    config: &Config,
    service: &Service,
    registry: &[(String, SandboxPolicy)],
) -> bool {
    !confinable_stacks(config, service, registry).is_empty()
}

/// A held single-instance lock: an advisory `flock` on `<state dir>/lock`, released on
/// drop or exit, so a crash releases it too. The file carries the holder's pid. One
/// `afkd` per state directory, whatever config it loads: two would double-run every
/// trigger, race the same claim, and break the single-writer status and journals.
#[derive(Debug)]
pub struct InstanceLock {
    _file: std::fs::File,
}

/// Why an [`InstanceLock`] could not be acquired.
#[derive(Debug)]
pub enum InstanceLockError {
    /// Another `afkd` already holds the run-lock.
    AlreadyRunning {
        /// The run-lock path the rival holds.
        path: PathBuf,
        /// The holder's pid, `None` if unreadable.
        pid: Option<u32>,
    },
    /// No anchor is set, so the state directory cannot be formed.
    HomeUnset,
    /// The lock file could not be created or locked.
    Io(std::io::Error),
}

impl std::fmt::Display for InstanceLockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRunning { path, pid } => {
                let who = match pid {
                    Some(pid) => format!(" (pid {pid})"),
                    None => String::new(),
                };
                write!(
                    f,
                    "another afkd is already running on this state directory{who} \
                     (lock held on {}); stop it first",
                    path.display()
                )
            }
            Self::HomeUnset => {
                write!(f, "{} to lock", paths::anchor_unset(Family::State))
            }
            Self::Io(err) => {
                write!(f, "could not acquire the single-instance lock: {err}")
            }
        }
    }
}

impl std::error::Error for InstanceLockError {}

/// How long [`acquire_instance_lock`] tries a held run-lock again before it refuses. A lock
/// is held for an instant without a daemon behind it: a holder's child keeps a copy of the
/// lock between its `fork` and its `exec`, and another afkd's probe takes and drops it.
const INSTANCE_LOCK_WAIT: Duration = Duration::from_millis(500);

/// How often a held run-lock is tried again within [`INSTANCE_LOCK_WAIT`].
const INSTANCE_LOCK_POLL: Duration = Duration::from_millis(10);

/// Acquires the single-instance run-lock for the process lifetime and stamps this pid. The
/// `flock`, not the pid bytes, is the truth, so a crash leaves nothing to clean up. A held
/// lock is tried again for up to [`INSTANCE_LOCK_WAIT`] before it refuses.
///
/// # Errors
///
/// Returns [`InstanceLockError::AlreadyRunning`] when another afkd still holds the lock after
/// that wait, [`InstanceLockError::HomeUnset`] when the state directory cannot be named, and
/// [`InstanceLockError::Io`] when the lock file cannot be created or locked.
pub fn acquire_instance_lock() -> Result<InstanceLock, InstanceLockError> {
    let state = paths::state_dir().ok_or(InstanceLockError::HomeUnset)?;
    acquire_instance_lock_at(&state, INSTANCE_LOCK_WAIT)
}

/// The env-free core of [`acquire_instance_lock`], which tries a held lock again for up to
/// `wait`; a zero `wait` is a single try. Its `create_dir_all` is what brings the state
/// directory into existence; nothing else creates that family.
fn acquire_instance_lock_at(
    home: &Path,
    wait: Duration,
) -> Result<InstanceLock, InstanceLockError> {
    use std::io::Write;

    std::fs::create_dir_all(home).map_err(InstanceLockError::Io)?;
    let lock_path = home.join(paths::RUN_LOCK_FILENAME);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(InstanceLockError::Io)?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(INSTANCE_LOCK_POLL);
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(InstanceLockError::AlreadyRunning {
                    pid: read_lock_pid(&lock_path),
                    path: lock_path,
                })
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(InstanceLockError::Io(err)),
        }
    }
    // Best-effort: a write fault does not void the lock already held.
    let _ = file.set_len(0);
    let _ = (&file).write_all(format!("{}\n", std::process::id()).as_bytes());
    let _ = (&file).flush();
    Ok(InstanceLock { _file: file })
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_lang::QueuePriority;
    use afkd_wire::card::validate_card;
    use afkd_wire::paths::{
        default_config_path, socket_path, state_path, status_file_path, DefaultConfigPathError,
    };
    use afkd_wire::tracefile::ReadTraceError;
    use std::sync::PoisonError;

    use crate::testconfig::{load_src, load_tree, write_tree};

    // The bootstrap concern moved to the sibling `bootstrap` module (ADR-0020 §3/§4);
    // its `pub(crate)` seeding entry points are reached by path here. `bootstrap_home`
    // / `BootstrapError` ride the crate-root re-export via `use super::*`.
    use crate::bootstrap::{bootstrap_into, CONFIG_TEMPLATE};

    /// A `Write` over a shared buffer, standing in for a run's `run.log` file handle.
    struct SharedBuf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// ADR-0059: the pure tty gate on the child-output branch. Over one tee
    /// (recording primary + installed run.log buffer), `to_stdout = true` (a by-hand
    /// foreground run) routes child output to the primary — child still prints to the
    /// terminal; `to_stdout = false` (a daemon) keeps the primary untouched, so the
    /// child firehose lands in `run.log` only and never reaches the journal. Both
    /// directions still fill `run.log`.
    #[test]
    fn child_output_sink_routes_by_tty() {
        use afkd_engine::log::{LogStream, RunFileTee};
        use afkd_engine::testutil::RecordingSink;

        let make_tee = || {
            let rec = RecordingSink::shared();
            let tee = Arc::new(RunFileTee::new(
                Arc::new(SystemLogClock::new()),
                Arc::clone(&rec) as Arc<dyn afkd_engine::log::LogSink>,
            ));
            let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
            tee.install(Box::new(SharedBuf(Arc::clone(&buf))));
            (tee, rec, buf)
        };

        // By hand (stdout is a terminal): the child branch is the whole tee, so the
        // primary (terminal) AND run.log both see the child line.
        let (tee, rec, buf) = make_tee();
        child_output_sink(&tee, true).write_line(LogStream::Stdout, b"[svc] child\n");
        assert_eq!(rec.lines().len(), 1, "by-hand: child reaches the terminal");
        assert!(
            !buf.lock().unwrap().is_empty(),
            "by-hand: run.log still gets it"
        );

        // Under a daemon (stdout is not a terminal): the child branch is file-only, so
        // the primary (journal) sees NOTHING while run.log still captures it.
        let (tee, rec, buf) = make_tee();
        child_output_sink(&tee, false).write_line(LogStream::Stdout, b"[svc] child\n");
        assert!(
            rec.lines().is_empty(),
            "daemon: child firehose stays off the journal",
        );
        assert!(
            !buf.lock().unwrap().is_empty(),
            "daemon: run.log still gets it"
        );
    }

    /// One shipped example: the entry file of a config tree under `examples/`, and the
    /// trigger kind of each service it loads. Keep in lockstep with the tree —
    /// `every_shipped_example_config_is_a_tested_contract` asserts the `daemon.afk`
    /// files on disk and this table name the same set, so a newly shipped example that
    /// is not listed here fails the build. The kinds are the lowered model's.
    struct ExpectedConfig {
        /// The entry file, relative to the `examples/` root (e.g.
        /// `"gallery/02-interval-job/daemon.afk"`).
        entry: &'static str,
        /// The trigger kind of each service the tree loads, in load order.
        kinds: &'static [&'static str],
    }

    /// Every config tree shipped under `examples/`, with the services it must load.
    /// This is the single source of truth for *what we ship and expect*; the
    /// directory walk in the test is checked against it, so an added or removed
    /// example is caught. Which *files* each tree reads is the binary's to prove:
    /// `crates/cli/tests/e2e_validate.rs` holds every `.afk` under `examples/` to a
    /// clean `afk validate` that reached it.
    const SHIPPED_EXAMPLES: &[ExpectedConfig] = &[
        ExpectedConfig {
            // The tour: one service per clock and watch kind, plus the `agents`
            // package it imports. `monthly` is exercised by lesson 19 instead.
            entry: "tour/daemon.afk",
            kinds: &["interval", "interval", "daily", "hourly", "fswatch"],
        },
        ExpectedConfig {
            entry: "gallery/02-interval-job/daemon.afk",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/03-daily-schedule/daemon.afk",
            kinds: &["daily"],
        },
        ExpectedConfig {
            entry: "gallery/04-hourly-window/daemon.afk",
            kinds: &["hourly"],
        },
        ExpectedConfig {
            entry: "gallery/05-watch-rebuild/daemon.afk",
            kinds: &["fswatch"],
        },
        ExpectedConfig {
            entry: "gallery/06-jail/daemon.afk",
            kinds: &["interval", "interval"],
        },
        ExpectedConfig {
            entry: "gallery/07-worktree/daemon.afk",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/08-service-lifecycle/daemon.afk",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/09-agent-permissions/daemon.afk",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/10-shared-proc/daemon.afk",
            kinds: &["daily", "fswatch"],
        },
        ExpectedConfig {
            entry: "gallery/12-import/daemon.afk",
            kinds: &["daily"],
        },
        ExpectedConfig {
            entry: "gallery/13-environment/daemon.afk",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/14-parallel/daemon.afk",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/15-background-service/daemon.afk",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/16-control-flow/daemon.afk",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/19-monthly-report/daemon.afk",
            kinds: &["monthly", "monthly", "monthly"],
        },
        ExpectedConfig {
            entry: "gallery/20-self-update/daemon.afk",
            kinds: &["interval", "fswatch"],
        },
        ExpectedConfig {
            entry: "gallery/21-webhook-doorbell/daemon.afk",
            kinds: &["webhook"],
        },
        ExpectedConfig {
            entry: "gallery/22-on-demand/daemon.afk",
            kinds: &["manual"],
        },
        ExpectedConfig {
            // The two managed services come before the `manual` controller that
            // drives them by name, so the lesson defines every name above its use.
            entry: "gallery/23-service-control/daemon.afk",
            kinds: &["interval", "interval", "manual"],
        },
        ExpectedConfig {
            entry: "gallery/24-constants/daemon.afk",
            kinds: &["interval"],
        },
        ExpectedConfig {
            // Three `interval` services: one `n(1)` and two `on` services whose counts are all
            // 1, so each keeps its plain name.
            entry: "gallery/25-service-instances/daemon.afk",
            kinds: &["interval", "interval", "interval"],
        },
        ExpectedConfig {
            entry: "gallery/26-file-guards/daemon.afk",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/27-config-reload/daemon.afk",
            kinds: &["fswatch"],
        },
        ExpectedConfig {
            // The entry declares no service of its own: both come from the `jobs`
            // package its one import loads, so this load covers the package's files.
            entry: "gallery/28-drop-in-directory/daemon.afk",
            kinds: &["daily", "interval"],
        },
        ExpectedConfig {
            entry: "gallery/29-queue-priority/daemon.afk",
            kinds: &["interval", "fswatch", "fswatch", "manual"],
        },
        ExpectedConfig {
            entry: "gallery/30-procs-as-tools/daemon.afk",
            kinds: &["manual"],
        },
    ];

    /// The `examples/` root, anchored at the crate so the walk is hermetic — the
    /// same anchor the example tests have always used.
    const EXAMPLES_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");

    /// Every entry file (`daemon.afk`) under `examples/`, as a path relative to the
    /// examples root (e.g. `"gallery/02-interval-job/daemon.afk"`). The walk is
    /// recursive, so a lesson in a new directory is found without a test edit, and it
    /// skips `plugins/`, which holds an installable plugin rather than a config.
    fn discover_shipped_configs() -> std::collections::BTreeSet<String> {
        fn walk(dir: &Path, root: &Path, out: &mut std::collections::BTreeSet<String>) {
            for entry in std::fs::read_dir(dir).expect("examples dir is readable") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    if path != root.join("plugins") {
                        walk(&path, root, out);
                    }
                } else if path.file_name().and_then(|n| n.to_str()) == Some("daemon.afk") {
                    let relative = path.strip_prefix(root).expect("under the examples root");
                    out.insert(relative.to_str().expect("utf-8 path").to_owned());
                }
            }
        }
        let root = Path::new(EXAMPLES_ROOT);
        let mut found = std::collections::BTreeSet::new();
        walk(root, root, &mut found);
        found
    }

    #[test]
    fn every_shipped_example_config_is_a_tested_contract() {
        // One authoritative, data-driven guard over EVERY config tree we ship under
        // `examples/`: load + validate + per-service trigger kind. Hermetic: it only
        // reads in-repo files via CARGO_MANIFEST_DIR and constructs/drops config
        // models; `configload::strict_with_env` and `build_hermetic` do no network,
        // no spawn, no filesystem mutation.

        // (1) Total coverage: the directory and the manifest must name the SAME set of
        // entry files. A new example slipped in untested, or a renamed / deleted one,
        // fails here with the symmetric difference — the reason adding an example
        // costs one manifest line.
        let on_disk = discover_shipped_configs();
        let in_manifest: std::collections::BTreeSet<String> = SHIPPED_EXAMPLES
            .iter()
            .map(|e| e.entry.to_owned())
            .collect();
        let unlisted: Vec<&String> = on_disk.difference(&in_manifest).collect();
        let missing: Vec<&String> = in_manifest.difference(&on_disk).collect();
        assert!(
            unlisted.is_empty() && missing.is_empty(),
            "examples/ and SHIPPED_EXAMPLES disagree.\n  \
             on disk but not in the manifest (a new example slipped in untested): {unlisted:?}\n  \
             in the manifest but not on disk (a renamed/deleted example): {missing:?}"
        );

        // (2) Per tree: loads and validates through the binary's load → build_services
        // path (minus the supervisor), then the trigger kind per service, in load
        // order. An `interval` silently lowered as `fswatch`, or a dropped/extra
        // service, fails here. The load reads the docs' check environment, which sets the
        // secrets an example reads at load as the machine that runs it does, so a tree
        // loads the same whatever this process's environment holds.
        let providers = ProviderRegistry::builtin();
        for entry in SHIPPED_EXAMPLES {
            let path = format!("{EXAMPLES_ROOT}/{}", entry.entry);
            let config = configload::strict_with_env(
                Path::new(&path),
                &providers.plugins,
                agents(),
                &afkd_lang::fence::doc_env,
            )
            .unwrap_or_else(|e| panic!("{} parses: {e:?}", entry.entry));
            build_hermetic(&providers, &config)
                .unwrap_or_else(|e| panic!("{} validates: {e:?}", entry.entry));
            let kinds: Vec<String> = service_plan(&config).map(|d| d.trigger_kind).collect();
            assert_eq!(kinds, entry.kinds, "{} trigger kinds differ", entry.entry);
        }
    }

    #[test]
    fn the_default_config_template_runs_only_welcome_and_reads_clean() {
        // The embedded `assets/default-config.afk` is the commented template afkd seeds into
        // the config directory on first run (ADR-0020 §5), in the language's syntax (reference
        // §12.2). A fresh `afkd` must do ONLY its harmless `welcome` echo — every realistic
        // example is commented out, so nothing can fail on a placeholder by default — through
        // the same load + build path `run` takes. It reads clean with zero edits: no error, no
        // warning, no `REPLACE_ME` outside a comment. And it is text afkd writes to the user's
        // disk, so it holds to the UI-string sweep: no em dash.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/default-config.afk");
        let config = load(path, &ProviderRegistry::builtin()).expect("the template parses");
        let names: Vec<&str> = config.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["welcome"],
            "the active config runs exactly `welcome`"
        );
        let services = build_services(
            &ProviderRegistry::builtin(),
            &config,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            &ProviderSettings::new(BTreeMap::new()),
            None,
            None,
            LogFormat::Console,
        )
        .expect("the welcome service constructs");
        assert_eq!(services.len(), 1);

        let report = validate_report(path, &ProviderRegistry::builtin());
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.lints.is_empty(), "{:?}", report.lints);
        assert_eq!(report.files, [PathBuf::from(path)]);

        for (i, line) in CONFIG_TEMPLATE.lines().enumerate() {
            assert!(
                line.trim_start().starts_with("//") || !line.contains("REPLACE_ME"),
                "active (non-comment) line {} contains REPLACE_ME: {line:?}",
                i + 1
            );
        }
        assert!(
            !CONFIG_TEMPLATE.contains('\u{2014}'),
            "the scaffolded config template must use plain hyphens, not em dashes"
        );
    }

    /// A tree whose `daemon.afk` holds a service and a test block that calls `sh`, with a
    /// `_test.afk` beside it that does not parse: nothing the daemon, `validate` or `load` reads.
    fn tests_tree() -> (tempfile::TempDir, PathBuf) {
        let main = format!(
            "{}\n\nhello :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n    $ echo 日本\n  }}\n}}\n\ntest \"shells out\" {{\n  _ = sh(\"git log\")\n}}\n",
            testconfig::kind_imports("manual")
        );
        write_tree(&[
            ("daemon.afk", main.as_str()),
            ("daemon_test.afk", "this is not a package\nx :: (\n"),
        ])
    }

    #[test]
    fn load_and_validate_skip_the_tests_a_broken_test_file_and_a_test_that_shells_out() {
        let (_dir, entry) = tests_tree();
        let providers = ProviderRegistry::builtin();
        let config = load(&entry, &providers).expect("the daemon's load skips tests");
        assert_eq!(config.services.len(), 1);
        validate(&entry, &providers).expect("validate skips tests");
        let report = validate_report(&entry, &providers);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files, std::slice::from_ref(&entry));
    }

    #[test]
    fn a_test_report_runs_the_tests_of_a_clean_config_and_checks_those_of_a_broken_one() {
        let main = format!(
            "{}\n\nhello :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n    $ echo 日本\n  }}\n}}\n\ntest \"holds\" {{\n  _ = len(\"日本\")\n}}\n",
            testconfig::kind_imports("manual")
        );
        let (dir, entry) = write_tree(&[
            ("daemon.afk", main.as_str()),
            (
                "daemon_test.afk",
                "test \"fails\" {\n  fail(\"こう言った\")\n}\n",
            ),
        ]);
        let plugins = tempfile::tempdir().unwrap();
        let root = PluginsRoot::at(plugins.path());

        let (ran, _) = test_report_from_root(&entry, &root, Tests::Run(&[]));
        assert!(ran.report.errors.is_empty(), "{:?}", ran.report.errors);
        let ended: Vec<(&str, bool)> = ran
            .tests
            .iter()
            .map(|test| (test.name.as_str(), test.failure.is_none()))
            .collect();
        assert_eq!(ended, [("holds", true), ("fails", false)]);
        let failure = ran.tests[1].failure.as_ref().expect("the second fails");
        assert_eq!(
            (failure.file.as_str(), failure.line, failure.reason.as_str()),
            ("daemon_test.afk", 2, "こう言った")
        );

        // `Check` reads them and runs none.
        let (checked, _) = test_report_from_root(&entry, &root, Tests::Check);
        assert!(checked.report.errors.is_empty() && checked.tests.is_empty());
        assert_eq!(checked.report.files.len(), 2);

        // A test file that does not load is an error on the card, and keeps no outcome.
        std::fs::write(
            dir.path().join("daemon_test.afk"),
            "this is not a package\n",
        )
        .unwrap();
        for tests in [Tests::Check, Tests::Run(&[])] {
            let (broken, _) = test_report_from_root(&entry, &root, tests);
            assert!(!broken.report.errors.is_empty());
            assert!(broken
                .report
                .errors
                .iter()
                .any(|finding| finding.error.to_string().contains("daemon_test.afk")));
            assert_eq!(broken.tests, Vec::new());
        }

        // The daemon's own surface reads none of it.
        let (tests, _) = tests_tree();
        let (report, _) =
            validate_from_root(&tests.path().join("daemon.afk"), &root, Reading::Daemon);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }

    #[test]
    fn update_wants_rewrites_the_file_with_a_want_and_leaves_every_other_untouched() {
        let main = format!(
            "{}\n\nhello :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n    $ echo 日本\n  }}\n}}\n\ntest \"snapshot\" {{\n  inspect( [ \"日本\", \"b\" ] )\n}}\n",
            testconfig::kind_imports("manual")
        );
        let (dir, entry) =
            write_tree(&[("daemon.afk", main.as_str()), ("other.afk", "X   ::   1\n")]);
        let plugins = tempfile::tempdir().unwrap();
        let root = PluginsRoot::at(plugins.path());

        // `Run` fails the test and keeps no want.
        let (ran, _) = test_report_from_root(&entry, &root, Tests::Run(&[]));
        assert!(ran.report.errors.is_empty(), "{:?}", ran.report.errors);
        assert!(ran.tests[0].failure.is_some());
        assert_eq!(ran.wants, Vec::new());

        let (updated, _) = test_report_from_root(&entry, &root, Tests::Update(&[]));
        assert!(
            updated.report.errors.is_empty(),
            "{:?}",
            updated.report.errors
        );
        assert!(updated.tests[0].failure.is_none());
        assert_eq!(updated.wants.len(), 1);
        let written = update_wants(&updated.wants).unwrap();
        assert_eq!(written, [(dir.path().join("daemon.afk"), 1)]);
        let text = std::fs::read_to_string(&entry).unwrap();
        assert_eq!(
            text,
            main.replace(
                "inspect( [ \"日本\", \"b\" ] )",
                "inspect([\"日本\", \"b\"], want=\"[ \\\"日本\\\", \\\"b\\\" ]\")"
            )
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("other.afk")).unwrap(),
            "X   ::   1\n"
        );

        // Written, the want holds: nothing more to update, and the test passes.
        let (again, _) = test_report_from_root(&entry, &root, Tests::Update(&[]));
        assert_eq!(again.wants, Vec::new());
        assert_eq!(update_wants(&again.wants), Ok(Vec::new()));
        let (ran, _) = test_report_from_root(&entry, &root, Tests::Run(&[]));
        assert!(ran.tests[0].failure.is_none(), "{:?}", ran.tests);
    }

    #[test]
    fn a_built_services_run_is_narrated_as_a_tree_on_its_sink() {
        // The daemon's wiring hands the runner the narration channel over the service's own
        // sink: a run of the built service writes the tree of its steps there, the root line
        // first and each step indented beneath it, with the label the sink's lines wear
        // (none here, as the TUI's and the JSON stream's carry none), and the command
        // runner writes none of its own.
        use afkd_engine::context::{RunContext, RunToken};
        use afkd_engine::signal::Signal;
        use afkd_engine::testutil::RecordingSink;

        let config = load_src(&service_src("manual", ""));
        let recording = RecordingSink::shared();
        let for_service = {
            let recording = Arc::clone(&recording);
            move |_: &str| Arc::clone(&recording) as Arc<dyn afkd_engine::log::LogSink>
        };
        let services = build_services(
            &ProviderRegistry::builtin(),
            &config,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            &ProviderSettings::new(BTreeMap::new()),
            Some(&for_service),
            None,
            LogFormat::Console,
        )
        .expect("the service constructs");
        let dir = tempfile::tempdir().unwrap();
        let base = RunContext::new(
            dir.path(),
            dir.path().join("scratch"),
            RunToken::new("base"),
        );
        assert_eq!(services[0].runner.run_once(&base), Signal::Proceed);
        assert_eq!(recording.trimmed(), ["on_run", "  $ true"]);
    }

    /// The one-service program whose `s :: service(<kind>)` carries `settings`, with a
    /// `work_dir` and an `on_run` of one command.
    fn service_src(kind: &str, settings: &str) -> String {
        named_service_src("s", kind, settings)
    }

    /// [`service_src`], the service named `name`.
    fn named_service_src(name: &str, kind: &str, settings: &str) -> String {
        let imports = testconfig::kind_imports(kind);
        format!(
            "{imports}\n\n{name} :: service({kind}) {{\n  {settings}\n  \
             work_dir \"/repo\"\n  on_run proc(run: afkd.Run) {{\n    $ true\n  }}\n}}\n"
        )
    }

    /// The config of one `s :: service(interval)` whose `work_dir` is `work_dir`.
    fn interval_at(work_dir: &str) -> Config {
        load_src(&format!(
            "import \"afkd\"; import \"svc:interval\"\n\ns :: service(interval) {{\n  every    1s\n  work_dir \"{work_dir}\"\n  \
             on_run proc(run: afkd.Run) {{\n    $ true\n  }}\n}}\n"
        ))
    }

    #[test]
    fn the_run_corpus_lands_under_each_anchor_per_service() {
        // Where each service's run tree goes (ADR-0050 §2/§6b, ADR-0075), on the writer's own
        // composition, against hard-coded paths rather than re-derived through the seams:
        //   - no `runs_dir`: afkd's **state** directory's `runs/` — not the `work_dir`, and no
        //     dot-directory;
        //   - no `runs_dir` and no anchor at all (an explicit `[PATH]` with every home unset):
        //     the project-relative `<root>/.afkd/runs`, which keeps its dot-directory and does
        //     NOT move with afkd's own files;
        //   - a `runs_dir` relocates every service wholesale, verbatim (no `runs` leaf), and
        //     two services sharing a `work_dir` still get distinct `<path>/<service>/`
        //     parents — the isolation that keeps an identical run id from colliding;
        //   - a package's service lands on the literal `pkg.name` segment.
        let manual = load_src(
            "import \"afkd\"; import \"svc:manual\"\n\nalpha :: service(manual) {\n  work_dir \"/srv/shared\"\n  \
             on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n",
        );
        let central = load_src(
            r#"import "afkd"; import "svc:manual"

            daemon {
              runs_dir "/central"
            }

            alpha :: service(manual) {
              work_dir "/srv/shared"
              on_run proc(run: afkd.Run) {
                $ true
              }
            }

            beta :: service(manual) {
              work_dir "/srv/shared"
              on_run proc(run: afkd.Run) {
                $ true
              }
            }
            "#,
        );
        let deploy = deploy_tree("");
        let state = Path::new("/home/u/.local/state/afkd");
        for (config, service, anchor, want) in [
            (
                &manual,
                "alpha",
                Some(state),
                "/home/u/.local/state/afkd/runs/alpha",
            ),
            (&manual, "alpha", None, "/srv/shared/.afkd/runs/alpha"),
            (&central, "alpha", Some(state), "/central/alpha"),
            (&central, "beta", Some(state), "/central/beta"),
            (
                &deploy,
                "deploy.nightly",
                Some(state),
                "/central/deploy.nightly",
            ),
        ] {
            let svc = config
                .services
                .iter()
                .find(|s| s.name == service)
                .unwrap_or_else(|| panic!("no service `{service}`"));
            assert_eq!(
                runs_base(config, anchor, &svc.root).join(name_segment(&svc.name)),
                Path::new(want),
                "{service} anchored at {anchor:?}"
            );
        }

        // A `keep_runs On_Fail` service's **live** scratch anchors on the OS temp dir with the
        // same segment encoding, `runs_dir`-blind; the fault-relocation destination is still
        // the `runs_dir` base.
        let ephemeral = deploy_tree("keep_runs On_Fail");
        let svc = &ephemeral.services[0];
        assert!(!svc.persist_runs, "the service opted out");
        assert_eq!(
            ephemeral_scratch_root(Path::new("/ramdisk"), svc),
            Path::new("/ramdisk/afkd/runs/deploy.nightly"),
        );
        assert_eq!(
            scratch_root(&ephemeral, svc),
            Path::new("/central/deploy.nightly")
        );

        // A package's service with `n(3)` is the pool's copy 0, `.0`, under the one `pkg.name`
        // segment (reference §12.7) under either anchor, carrying its own index and no count: the
        // pool's size changes, so no `hash % COUNT` sharding is sound over it.
        let tree = |daemon: &str| {
            load_tree(&[
                ("daemon.afk", format!("\n\nimport \"selfdev\"\n{daemon}")),
                (
                    "selfdev/selfdev.afk",
                    "import \"afkd\"; import \"svc:manual\"\n\ndevelop :: service(manual) {\n  instances n(3)\n  \
                     on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n".to_owned(),
                ),
            ])
        };
        let copies = tree("");
        let relocated = tree("\ndaemon {\n  runs_dir \"/central\"\n}\n");
        assert_eq!(copies.services.len(), 1);
        for (i, (svc, moved)) in copies.services.iter().zip(&relocated.services).enumerate() {
            assert_eq!(svc.name, format!("selfdev.develop.{i}"));
            assert_eq!(
                runs_base(&copies, Some(state), &svc.root).join(name_segment(&svc.name)),
                state.join(format!("runs/selfdev.develop.{i}"))
            );
            assert_eq!(
                scratch_root(&relocated, moved),
                PathBuf::from(format!("/central/selfdev.develop.{i}"))
            );
            let env = |key: &str| {
                svc.env
                    .iter()
                    .find(|b| b.name == key)
                    .map(|b| b.value.clone())
            };
            assert_eq!(
                env(afkd_lang::ENV_INSTANCE),
                Some(i.to_string()),
                "{}",
                svc.name
            );
            assert_eq!(env("AFKD_INSTANCE_COUNT"), None, "{}", svc.name);
        }
    }

    #[test]
    fn every_service_built_from_one_config_is_handed_the_one_roster() {
        // The roster is a config-wide fact, so it is computed once per build and shared:
        // computed per service, a load of `n` services pays `n` rosters of `n` names each.
        // Both builds — `validate`'s wiring pass and the run path — hand every service's
        // trigger the same `Arc`, holding what `service_roster` says: one entry per
        // authored service, a pool collapsed to its base, in config order.
        thread_local! {
            static HANDED: std::cell::RefCell<Vec<Arc<[String]>>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        fn recording(
            settings: &SettingsTree,
            ctx: &ServiceCtx,
            groups: &Arc<ChildProcessGroups>,
        ) -> Result<BuiltTrigger, ConfigError> {
            HANDED.with(|handed| handed.borrow_mut().push(Arc::clone(&ctx.service_roster)));
            let Some(TriggerProvision::Builtin(manual)) =
                ProviderRegistry::builtin().trigger(MANUAL_KIND)
            else {
                unreachable!("`manual` is compiled in")
            };
            manual(settings, ctx, groups)
        }
        let config = load_tree(&[
            ("daemon.afk", "\n\nimport \"selfdev\"\n"),
            (
                "selfdev/selfdev.afk",
                r#"import "afkd"; import "svc:manual"

                develop :: service(manual) {
                  instances n(3)
                  on_run proc(run: afkd.Run) {
                    $ true
                  }
                }

                discuss :: service(manual) {
                  on_run proc(run: afkd.Run) {
                    $ true
                  }
                }
                "#,
            ),
        ]);
        let providers = ProviderRegistry::builtin().with_trigger(MANUAL_KIND, recording);
        let built = |pass: &str| {
            let handed = HANDED.with(std::cell::RefCell::take);
            assert_eq!(
                handed.len(),
                config.services.len(),
                "{pass}: one build per service"
            );
            for roster in &handed {
                assert!(
                    Arc::ptr_eq(roster, &handed[0]),
                    "{pass}: every service is handed the one roster"
                );
            }
            assert_eq!(*handed[0], ["selfdev.develop", "selfdev.discuss"], "{pass}");
        };

        let findings = collect_wiring_errors(&providers, &config, Path::new("/etc/afkd.conf"));
        assert!(findings.is_empty(), "{findings:?}");
        built("validate");
        build_services(
            &providers,
            &config,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            &ProviderSettings::new(BTreeMap::new()),
            None,
            None,
            LogFormat::Console,
        )
        .expect("constructs");
        built("run");
    }

    /// A `runs_dir "/central"` entry file importing package `deploy`, whose one service
    /// `nightly` carries `settings`.
    fn deploy_tree(settings: &str) -> Config {
        load_tree(&[
            (
                "daemon.afk",
                "\n\nimport \"deploy\"\n\ndaemon {\n  runs_dir \"/central\"\n}\n".to_owned(),
            ),
            (
                "deploy/deploy.afk",
                format!(
                    "import \"afkd\"; import \"svc:interval\"\n\nnightly :: service(interval) {{\n  every 1s\n  {settings}\n  \
                     on_run proc(run: afkd.Run) {{\n    $ true\n  }}\n}}\n"
                ),
            ),
        ])
    }

    #[test]
    fn plan_run_refuses_no_service_and_describes_the_rest() {
        // A config with no service has nothing to run and says so; otherwise each service is
        // described with its trigger kind and where it works.
        let none = load_src("\n\nw :: proc() {\n  $ true\n}\n");
        assert_eq!(plan_run(&none), RunPlan::NoService);

        let cfg = load_src(
            r#"import "afkd"; import "svc:interval"; import "svc:manual"

            work :: service(manual) {
              work_dir "/repo"
              on_run proc(run: afkd.Run) {
                $ a
                $ b
              }
            }

            tick :: service(interval) {
              every 5s
              on_run proc(run: afkd.Run) {
                $ true
              }
            }
            "#,
        );
        let plan: Vec<_> = service_plan(&cfg)
            .map(|d| (d.name, d.trigger_kind))
            .collect();
        assert_eq!(
            plan,
            [
                ("work".to_owned(), "manual".to_owned()),
                ("tick".to_owned(), "interval".to_owned())
            ]
        );
        assert_eq!(
            service_plan(&cfg).next().map(|d| d.working_location),
            Some(PathBuf::from("/repo"))
        );
        match plan_run(&cfg) {
            RunPlan::Describe(lines) => assert_eq!(lines.len(), 2),
            other @ RunPlan::NoService => panic!("expected describe, got {other:?}"),
        }
    }

    #[test]
    fn wrap_service_sandbox_leaves_an_empty_body_unwrapped() {
        // The helper seam, called directly because it is the ONE path all three call
        // sites take — `init`, `cleanup`, and the trigger body, the last of which the
        // built `SupervisedService` does not expose (it moves into `ServiceDef`). An
        // empty `run { }` under the property therefore produces no sandbox for the
        // interpreter to enter, so no sandbox node is opened into a `trace.jsonl`, and no
        // step of it reaches a `run.log`'s tree.
        let code = afkd_engine::testutil::shell_body("echo 'r — 実行'")
            .code()
            .cloned()
            .map(Arc::new);
        let locked = Some("locked".to_owned());

        let empty = wrap_service_sandbox(locked.as_deref(), None);
        assert!(
            empty.is_empty() && empty.sandbox().is_none(),
            "an empty body under `jail NAME` stays empty: {empty:?}"
        );
        // Parity: the same property over real code still confines it, so the empty arm
        // cannot over-apply.
        let wrapped = wrap_service_sandbox(locked.as_deref(), code.as_ref());
        assert_eq!(wrapped.sandbox(), Some("locked"));
        assert_eq!(wrapped.code(), code.as_deref());
        // Parity: the unsandboxed arm is untouched on both shapes.
        assert_eq!(wrap_service_sandbox(None, None), Body::default());
        assert_eq!(
            wrap_service_sandbox(None, code.as_ref()),
            Body::new(code.clone())
        );
    }

    #[test]
    fn docs_triggers_section_covers_every_trigger_kind() {
        // The trigger reference must document exactly the compiled-in kind set of the
        // language it describes: no missing kind (a born-incomplete reference) and no
        // stale or renamed one. Slice the `## Triggers` section and compare its
        // `### \`<kind>\`` headings against the config language's
        // `afkd_lang::schema::TRIGGER_KINDS` (the same manifest-relative path reaches the
        // doc as `bootstrap`'s skill-parity test reaches `../../skills`).
        let doc = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/configuration.md"
        ))
        .expect("the configuration reference");

        // The section runs from its `## Triggers` heading to the next level-2 (`## `)
        // heading; the kind sub-headings inside are level-3 (`### `), so they survive.
        let after = doc
            .split_once("## Triggers")
            .expect("a `## Triggers` section")
            .1;
        let section = after.split_once("\n## ").map_or(after, |(s, _)| s);

        // Each kind heading is `### \`<kind>\` …`; take the first backtick-quoted
        // token of every `### ` line (so `### \`fswatch\` (files)` reads as `fswatch`).
        let documented: Vec<&str> = section
            .lines()
            .filter_map(|l| l.strip_prefix("### "))
            .filter_map(|l| l.strip_prefix('`'))
            .filter_map(|l| l.split('`').next())
            .collect();

        let kinds = afkd_lang::schema::TRIGGER_KINDS;
        for kind in &kinds {
            assert!(
                documented.contains(kind),
                "trigger kind `{kind}` has no `### \\`{kind}\\`` heading in the Triggers \
                 reference; documented: {documented:?}"
            );
        }
        // ...and no heading for a kind the language does not have (a stale/renamed one).
        for got in &documented {
            assert!(
                kinds.contains(got),
                "Triggers reference has a `### \\`{got}\\`` heading for a kind the \
                 language does not compile in; compiled in: {kinds:?}"
            );
        }
    }

    #[test]
    fn grammar_covers_the_full_language_vocabulary() {
        // The VS Code syntax grammar — which the site's highlighters read unchanged — is a
        // hand-transcribed second copy of the language's vocabulary; nothing else in the
        // tree reads it, so a new reserved word can ship without ever touching it and CI
        // stays green (the config just fails to highlight). This guard closes that gap: it
        // holds the *union* of literal words in the grammar's vocabulary rules between two
        // sets drawn from the language's own word tables. The required words — §2.5's
        // reserved words (`afkd_lang::reserved_words`), the compiled-in trigger kinds
        // (`afkd_lang::schema`), the words a type is spelled with (`afkd_lang::type_words`,
        // the type parser's own tables) and the import's `as` (`afkd_lang::IMPORT_AS`, the
        // word the import parser reads) — must each be a grammar word, and every grammar word
        // must be an allowed one: a required word or a std name. A std package's name is
        // painted by its position before a `.`, as any package's is, so the grammar lists none
        // but `fs`, `git` and `env`, which it paints wherever they stand. Add a reserved word
        // or a kind to the language without patching the JSON and this goes red; leave a
        // stale/renamed word in the JSON and it goes red too.
        //
        // The union (not per-rule) comparison is deliberate: highlighting is
        // highlighting, so the symptom is "a word fails to colour", which union coverage
        // catches regardless of which rule a word is grouped under — robust to a
        // tmLanguage restructure.

        // Deliberate grammar-only tokens, if any ever become necessary (aim: empty).
        // A future intentional divergence is a one-line, reviewed edit here rather than
        // a silently loosened test.
        const ALLOWLIST: &[&str] = &[];

        // Rules that paint comments, literals, embedded text or names by their shape, not
        // vocabulary: their groups are units, captures or escapes, never words. Everything
        // else is a vocabulary rule whose parenthesised alternations are keyword literals.
        // This by-name list is the one place the guard couples to the grammar's structure
        // — stable, semantic names. The `shell-*` rules read another language's text, so a
        // literal alternation in one (`(if|then|fi)`) would be shell's words, not afkd's.
        const NON_VOCAB_RULES: &[&str] = &[
            "shebang",
            "block-comment",
            "line-comment",
            "shell-line",
            "shell-text",
            "shell-escape",
            "shell-comment",
            "shell-string-double",
            "shell-string-single",
            "shell-variable",
            "shell-operator",
            "shell-option",
            "backtick-string",
            "string",
            "escape",
            "escape-interp",
            "interpolation",
            "interpolation-braces",
            "declaration",
            "package",
            "duration",
            "number",
            "constant-name",
            "type-name",
        ];

        // The literal alternatives of a regex: the contents of each
        // top-level `(…)` group, split on `|`, keeping only *pure literals* — a
        // name-capture pattern like `[A-Za-z_][\w-]*` starts with `[` and so is
        // dropped, and so is any alternative carrying a regex metacharacter. (The
        // filter must never be loosened to extract capture patterns as vocabulary.)
        fn is_pure_literal(alt: &str) -> bool {
            let mut chars = alt.chars();
            match chars.next() {
                Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
                _ => return false,
            }
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        }
        fn literal_words(regex: &str, out: &mut std::collections::BTreeSet<String>) {
            let chars: Vec<char> = regex.chars().collect();
            let mut i = 0;
            let mut depth = 0usize;
            let mut group = String::new();
            while i < chars.len() {
                let c = chars[i];
                if c == '\\' {
                    // Skip the escaped char (`\b`, `\s`, an escaped paren, …).
                    i += 2;
                    continue;
                }
                match c {
                    '(' => {
                        if depth == 0 {
                            group.clear();
                        }
                        depth += 1;
                    }
                    ')' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            for alt in group.split('|') {
                                if is_pure_literal(alt) {
                                    out.insert(alt.to_owned());
                                }
                            }
                        }
                    }
                    _ if depth >= 1 => group.push(c),
                    _ => {}
                }
                i += 1;
            }
        }
        // A rule's own `match`/`begin`, then every rule nested in its `patterns`: the
        // kind argument and the namespaces keep their words one level down. An
        // `include` names another repository rule, which is visited under its own name.
        fn rule_words(rule: &serde_json::Value, out: &mut std::collections::BTreeSet<String>) {
            for field in ["match", "begin"] {
                if let Some(regex) = rule.get(field).and_then(|v| v.as_str()) {
                    literal_words(regex, out);
                }
            }
            for nested in rule["patterns"].as_array().into_iter().flatten() {
                rule_words(nested, out);
            }
        }

        let grammar_src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tools/vscode-afkd/syntaxes/afk.tmLanguage.json"
        ))
        .expect("the VS Code grammar");
        let grammar: serde_json::Value =
            serde_json::from_str(&grammar_src).expect("the grammar is valid JSON");
        let repository = grammar["repository"]
            .as_object()
            .expect("the grammar has a repository");
        let mut grammar_words = std::collections::BTreeSet::new();
        for (name, rule) in repository {
            if !NON_VOCAB_RULES.contains(&name.as_str()) {
                rule_words(rule, &mut grammar_words);
            }
        }
        for token in ALLOWLIST {
            grammar_words.remove(*token);
        }

        // The required vocabulary, derived from the language's own tables: every reserved
        // word, each of which the checker's own predicate must agree is one (so the list
        // cannot drift from what `is_reserved_word` refuses), the compiled-in trigger kinds a
        // `service(kind)` names, and the type words, the import's `as` and the `daemon` that
        // opens the daemon's settings block, which are not reserved. The allowed vocabulary
        // adds the names the std imports bind (`afkd`, `fs`, `claude`, …), which are not
        // reserved either and need no word of their own in the grammar.
        let reserved = afkd_lang::reserved_words();
        assert!(!reserved.is_empty(), "the language reserves no words");
        let mut required: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for word in reserved {
            assert!(
                afkd_lang::is_reserved_word(word),
                "`{word}` is listed as reserved but the checker does not refuse it"
            );
            required.insert(word.to_string());
        }
        for kind in afkd_lang::schema::TRIGGER_KINDS {
            required.insert(kind.to_owned());
        }
        for word in afkd_lang::type_words() {
            required.insert(word.to_owned());
        }
        required.insert(afkd_lang::IMPORT_AS.to_owned());
        required.insert("daemon".to_owned());
        let mut allowed = required.clone();
        for name in afkd_lang::std_names(agents()) {
            allowed.insert(name.to_owned());
        }

        // The Proof direction: a reserved word or kind the grammar does not highlight.
        let missing: Vec<&String> = required.difference(&grammar_words).collect();
        assert!(
            missing.is_empty(),
            "reserved words or kinds are not highlighted by the VS Code grammar (add them \
             to tools/vscode-afkd/syntaxes/afk.tmLanguage.json): {missing:?}"
        );
        // The staleness direction: a grammar word the language no longer has.
        let stale: Vec<&String> = grammar_words.difference(&allowed).collect();
        assert!(
            stale.is_empty(),
            "the VS Code grammar highlights words the language does not reserve \
             (remove them from tools/vscode-afkd/syntaxes/afk.tmLanguage.json, or \
             allowlist them in this test if deliberate): {stale:?}"
        );
    }

    #[test]
    fn skill_prep_resolves_project_then_user() {
        // The assembled skill-prep config (ADR-0017 §4/§5/§8, ADR-0075). Each
        // registered worker kind maps to the staging subdir its provider declares, and an
        // unknown kind to none — a registered kind missing here would make its agents'
        // `skills` a silent no-op. A name then resolves from the first tier that holds it:
        // the project's `<work_dir>/.afkd/skills` (ADR-0019's namespace, which does NOT
        // move), then the user tier `<config dir>/skills` — `$AFKD_HOME/skills`, flat, when
        // the override is set. An absent tier is skipped silently (the bootstrap never
        // creates the user one), and a name no tier holds is dropped.
        let cfg = interval_at("/repo");
        let prep = skill_prep_for(&cfg.services[0], &ProviderRegistry::builtin());
        assert_eq!(
            prep.staging_subdir(afkd_claude::WORKER_KIND),
            Some(afkd_claude::skill_staging_subdir())
        );
        assert_eq!(
            prep.staging_subdir(afkd_codex::WORKER_KIND),
            Some(afkd_codex::skill_staging_subdir())
        );
        assert_eq!(prep.staging_subdir("no-such-kind"), None);

        let _guard = ENV_LOCK.lock().expect("env lock");
        let plant = |dir: &Path| {
            std::fs::create_dir_all(dir).expect("skill dir");
            std::fs::write(dir.join("SKILL.md"), "---\ndescription: d\n---\n").expect("write");
        };
        let resolve = |anchors: &[(&str, &str)], work_dir: &Path, name: &str| {
            let prior = swap_anchors(anchors);
            let cfg = interval_at(&work_dir.display().to_string());
            let resolved = skill_prep_for(&cfg.services[0], &ProviderRegistry::builtin())
                .resolve(&[name.into()], &afkd_system::RealFileSystem);
            restore_home(prior);
            resolved
                .into_iter()
                .map(|skill| skill.dir)
                .collect::<Vec<_>>()
        };
        let no_project = Path::new("/no-project-skills-here");

        let empty = tempfile::tempdir().expect("tempdir");
        bootstrap_into(&config_dir_in(empty.path())).expect("bootstrap");
        assert!(
            !user_skills_in(empty.path()).exists(),
            "the user tier is absent"
        );
        let home = empty.path().to_str().expect("utf8");
        assert!(
            resolve(&[("HOME", home)], no_project, "telegram").is_empty(),
            "with nothing planted, `telegram` resolves nowhere"
        );

        let user = tempfile::tempdir().expect("tempdir");
        let user_skill = user_skills_in(user.path()).join("telegram");
        plant(&user_skill);
        let home = user.path().to_str().expect("utf8");
        assert_eq!(
            resolve(&[("HOME", home)], no_project, "telegram"),
            [user_skill],
            "the user tier holds it"
        );

        let afkd_home = tempfile::tempdir().expect("tempdir");
        let override_skill = afkd_home.path().join(SKILLS_SUBDIR_LEAF).join("telegram");
        plant(&override_skill);
        let afkd = afkd_home.path().to_str().expect("utf8");
        assert_eq!(
            resolve(
                &[("AFKD_HOME", afkd), ("HOME", home)],
                no_project,
                "telegram"
            ),
            [override_skill],
            "the user tier follows `$AFKD_HOME`, flat"
        );

        let project = tempfile::tempdir().expect("tempdir");
        let project_skill = project.path().join(".afkd/skills/dup/skill");
        plant(&project_skill);
        plant(&user_skills_in(user.path()).join("dup/skill"));
        assert_eq!(
            resolve(&[("HOME", home)], project.path(), "dup/skill"),
            [project_skill],
            "the project tier shadows the user tier"
        );
        assert!(
            resolve(&[("HOME", home)], project.path(), "nonexistent/skill").is_empty(),
            "a name no tier holds is dropped"
        );
    }

    #[test]
    fn uses_in_sandbox_reads_every_sandbox_code_names() {
        // A body confines through `jailed`, which is code, not an `in_sandbox`
        // step. Each service reaches its jail another way: straight in the slot, two
        // procs down, naming a second jail, in an `else`, in `on_stop` alone, and in a
        // `parallel for` branch. Every one applies a sandbox, so every one must read as
        // confined — an under-report runs it unconfined (ADR-0011 §5).
        let cfg = load_src(
            r#"import "afkd"; import "svc:interval"

            work_jail :: jail { network []; read_write [ "/tmp" ]; read_only [ "/usr" ] }
            other :: jail { network "*:443" }

            inner :: proc() {
              jailed work_jail {
                $ echo "ünïcode — inner" > ok.txt
              }
            }
            outer :: proc() {
              inner()
            }

            direct :: service(interval) {
              every 1s
              on_run proc(run: afkd.Run) {
                $ echo before
                jailed work_jail {
                  $ echo OK > ok.txt
                }
              }
            }
            via_proc :: service(interval) {
              every 1s
              on_run proc(run: afkd.Run) {
                outer()
              }
            }
            via_other :: service(interval) {
              every 1s
              on_run proc(run: afkd.Run) {
                $ echo before
                jailed other {
                  $ true
                }
              }
            }
            in_else :: service(interval) {
              every 1s
              on_run proc(run: afkd.Run) {
                match sh("true") {
                  Ok(_) => {
                    $ true
                  }
                  Err(_) => {
                    jailed work_jail {
                      $ true
                    }
                  }
                }
              }
            }
            in_on_stop :: service(interval) {
              every 1s
              on_run proc(run: afkd.Run) {
                $ true
              }
              on_stop proc() {
                jailed work_jail {
                  $ echo torn >> cleanup.txt
                }
              }
            }
            in_parallel_for :: service(interval) {
              every 1s
              on_run proc(run: afkd.Run) {
                parallel for _x in [ "a", "b" ] {
                  jailed work_jail {
                    $ true
                  }
                }
              }
            }
            no_jail :: service(interval) {
              every 1s
              on_run proc(run: afkd.Run) {
                $ echo "no jail here"
              }
            }
            "#,
        );
        let by_name = |n: &str| cfg.services.iter().find(|s| s.name == n).unwrap();
        let registry = sandbox_registry(&cfg.sandboxes);
        for name in [
            "direct",
            "via_proc",
            "via_other",
            "in_else",
            "in_on_stop",
            "in_parallel_for",
        ] {
            assert!(
                uses_in_sandbox(&cfg, by_name(name), &registry),
                "{name} applies a sandbox but reads as running with no jail"
            );
        }
        assert!(!uses_in_sandbox(&cfg, by_name("no_jail"), &registry));
        // The registry it reads is key-blind (ADR-0015 §2): each defined name paired with its
        // opaque policy tree, moved whole.
        assert_eq!(
            registry
                .iter()
                .map(|(name, policy)| (name.as_str(), policy.policy()))
                .collect::<Vec<_>>(),
            [
                ("work_jail", &cfg.sandboxes[0].policy),
                ("other", &cfg.sandboxes[1].policy)
            ]
        );
        // The walk yields the sandbox each service names, not just "something".
        let names = |n: &str| {
            confinable_stacks(&cfg, by_name(n), &registry)
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names("direct"), vec!["work_jail"]);
        assert_eq!(names("via_proc"), vec!["work_jail"]);
        assert_eq!(names("via_other"), vec!["other"]);
    }

    /// Builds a config's service graph and walks it for host requirements — the
    /// EXACT `doctor` front-half (`build_services` then `gather_host_requirements`),
    /// so the gather tests exercise the real graph-walk over stored node data.
    fn gather_for(src: &str) -> Vec<HostRequirement> {
        gather_with(&ProviderRegistry::builtin(), &load_src(src))
    }

    /// [`gather_for`] against an explicit registry — the seam a plugin-provided kind's
    /// declared requirements arrive through (ADR-0082). `gather_for` delegates here, so the
    /// two can never describe different halves of `doctor`.
    fn gather_with(providers: &ProviderRegistry, cfg: &Config) -> Vec<HostRequirement> {
        let process_groups = ChildProcessGroups::new();
        let services = build_services(
            providers,
            cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            &ProviderSettings::new(BTreeMap::new()),
            None,
            None,
            LogFormat::Console,
        )
        .expect("constructs");
        gather_host_requirements(&services)
    }

    #[test]
    fn gather_declares_each_host_need_once() {
        // `doctor`'s front half: each construct declares its host needs as node data at the
        // construct boundary, and the graph-walk reads them back with no construct named here
        // (ADR-0014 §7). An agent declares its worker's CLI — the router builds exactly the
        // provider a config names, so a codex-only config needs no claude. A service that
        // applies a sandbox declares one `Confinable` probe naming the policy, however it
        // applies it: the `jail` setting (folded in from the config, so a service whose
        // slots are all empty still probes), or a `jailed` block after an unconfined
        // command. Defining a sandbox is not confinement (ADR-0015 §2), triggers declare
        // nothing, and identical requirements de-duplicate across nodes.
        type Names = &'static [&'static str];
        let sandboxed = |setting: &str, body: &str| {
            format!(
                "import \"afkd\"; import \"svc:interval\"\n\n\
                 repo_only :: jail {{ network []; read_write [ \"/repo\" ] }}\n\n\
                 a :: service(interval) {{\n  every 1s\n  work_dir \"/repo\"\n  {setting}\n  \
                 on_run proc(run: afkd.Run) {{\n    {body}\n  }}\n}}\n"
            )
        };
        let agent = |kind: &str, settings: &str| {
            format!(
                "import \"afkd\"; import \"svc:interval\"; import \"ai:{kind}\"\n\n\
                 coder :: agent({kind}){settings}\n\n\
                 tick :: service(interval) {{\n  every 1s\n  jail unconfined\n  \
                 on_run proc(run: afkd.Run) {{\n    \
                 _ = ask coder(\"hi\")\n  }}\n}}\n"
            )
        };
        let two_on_one = format!(
            "{}\nb :: service(interval) {{\n  every 1s\n  work_dir \"/repo\"\n  jail repo_only\n  \
             on_run proc(run: afkd.Run) {{\n    $ true\n  }}\n}}\n",
            sandboxed("jail repo_only", "$ true")
        );
        let rows: [(&str, String, Names, Names, Names); 8] = [
            ("a claude agent", agent("claude", ""), &["claude"], &[], &[]),
            (
                "a codex agent",
                agent("codex", " { model \"gpt-5.1-codex\"; effort High }"),
                &["codex"],
                &["claude"],
                &[],
            ),
            (
                "the jail setting",
                sandboxed("jail repo_only", "$ true"),
                &[],
                &[],
                &["repo_only"],
            ),
            (
                "the setting over empty bodies",
                sandboxed("jail repo_only", ""),
                &[],
                &[],
                &["repo_only"],
            ),
            (
                "a `jailed` block",
                sandboxed(
                    "",
                    "$ echo before\n    jailed repo_only {\n      $ echo OK > ok.txt\n    }",
                ),
                &[],
                &[],
                &["repo_only"],
            ),
            (
                "a defined but unapplied jail",
                sandboxed("", "$ true"),
                &[],
                &[],
                &[],
            ),
            (
                "an interval-only config",
                service_src("interval", "every 1s"),
                &[],
                &[],
                &[],
            ),
            (
                "two services on one jail",
                two_on_one,
                &[],
                &[],
                &["repo_only"],
            ),
        ];
        for (what, src, present, absent, confined) in rows {
            let reqs = gather_for(&src);
            let programs: Vec<&str> = reqs
                .iter()
                .filter_map(|r| match r {
                    HostRequirement::Executable { program, .. } => Some(program.as_str()),
                    _ => None,
                })
                .collect();
            let confinables: Vec<&str> = reqs
                .iter()
                .filter_map(|r| match r {
                    HostRequirement::Confinable { name, .. } => Some(name.as_str()),
                    _ => None,
                })
                .collect();
            for program in present {
                assert!(
                    programs.contains(program),
                    "{what}: needs {program}: {reqs:?}"
                );
            }
            for program in absent {
                assert!(
                    !programs.contains(program),
                    "{what}: no {program}: {reqs:?}"
                );
            }
            assert_eq!(confinables, confined, "{what}: {reqs:?}");
            if present.is_empty() && confined.is_empty() {
                assert!(reqs.is_empty(), "{what} declares nothing: {reqs:?}");
            }
        }
    }

    #[test]
    fn doctor_front_half_gathers_skill_executables_deduped() {
        // ADR-0044: the app folds each resolved skill's declared executables into the
        // owning service's requirements, DEDUPED BY PROGRAM. Two skills sharing
        // `python3` collapse to one requirement; a git-using forge skill also adds
        // `git`. Driven through the EXACT front-half `doctor` uses (`build_services` →
        // `gather_host_requirements`), planting under the service's PROJECT root only
        // (no `$HOME` mutation) so the resolution is deterministic.
        let tmp = tempfile::tempdir().expect("tempdir");
        let skills = tmp.path().join(".afkd").join("skills");
        for (name, decl) in [("forge", "[python3, git]"), ("other", "[python3]")] {
            let dir = skills.join(name);
            std::fs::create_dir_all(&dir).expect("skill dir");
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\nrequires-executables: {decl}\n---\n"),
            )
            .expect("write SKILL.md");
        }
        let src = format!(
            r#"import "afkd"; import "svc:interval"; import "ai:claude"

            a :: agent(claude) {{ skills "forge", "other" }}

            s :: service(interval) {{
              every    1s
              work_dir "{}"
              jail     unconfined
              on_run proc(run: afkd.Run) {{
                _ = ask a("x")
              }}
            }}
            "#,
            tmp.path().display()
        );
        let reqs = gather_for(&src);
        let python3 = reqs
            .iter()
            .filter(|r| matches!(r, HostRequirement::Executable { program, .. } if program == "python3"))
            .count();
        assert_eq!(python3, 1, "the shared python3 collapses to one: {reqs:?}");
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                HostRequirement::Executable { program, .. } if program == "git"
            )),
            "the forge skill declares git: {reqs:?}"
        );
    }

    #[test]
    fn a_service_of_on_is_a_not_ready_row_on_a_daemon_that_is_not_joined() {
        let config = load_src(
            r#"import "afkd"; import "svc:interval"

            pacer :: service(interval) {
              every     1h
              instances on({ "*": n(1) })
              on_run proc(run: afkd.Run) {
                $ true
              }
            }

            crew :: service(interval) {
              every     1h
              instances on({ "alpha-*": n(2) })
              on_run proc(run: afkd.Run) {
                $ true
              }
            }

            plain :: service(interval) {
              every     1h
              instances n(2)
              on_run proc(run: afkd.Run) {
                $ true
              }
            }

            single :: service(interval) {
              every 1h
              on_run proc(run: afkd.Run) {
                $ true
              }
            }
            "#,
        );
        // Not joined, one row for each `on` service, named as it is written.
        let rows = instances_findings(&config, false);
        let seen: Vec<(&str, Option<&str>, ProbeOutcome)> = rows
            .iter()
            .map(|row| (row.label.as_str(), row.target.as_deref(), row.outcome))
            .collect();
        assert_eq!(
            seen,
            [
                ("instances", Some("pacer"), ProbeOutcome::NotReady),
                ("instances", Some("crew"), ProbeOutcome::NotReady),
            ]
        );
        assert_eq!(
            rows[0].reason,
            "on places copies by the machine's name on afkd.sh, and this daemon is not joined, \
             so it runs none of them"
        );
        // Joined, it runs them by the machine's name.
        assert_eq!(
            instances_findings(&config, true),
            Vec::<ProbeFinding>::new()
        );
        // No `on` service, no row, joined or not.
        let none = load_src(
            "import \"afkd\"; import \"svc:interval\"\n\nplain :: service(interval) {\n  every 1h\n  \
             instances n(2)\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n",
        );
        assert_eq!(instances_findings(&none, false), Vec::<ProbeFinding>::new());
    }

    // --- ADR-0017 §5: an unresolvable `skills` name (validate warns / doctor fails) ---

    /// An agent declaring the skill `kanban/commenting`, which no tier provides, with the
    /// given `work_dir`.
    fn unresolved_skill_src(work_dir: &Path) -> String {
        format!(
            "import \"afkd\"; import \"svc:interval\"; import \"ai:claude\"\n\n\
             bot :: agent(claude) {{ skills \"kanban/commenting\" }}\n\n\
             discuss :: service(interval) {{\n\
             \x20 every    1s\n\
             \x20 work_dir \"{}\"\n\
             \x20 jail     unconfined\n\
             \x20 on_run proc(run: afkd.Run) {{\n\
             \x20   _ = ask bot(\"x\")\n\
             \x20 }}\n\
             }}\n",
            work_dir.display()
        )
    }

    /// The `skill` findings of a `doctor` run over `reqs` — target and outcome, in
    /// declaration order. Drives the REAL probe executor against the real host (a stat
    /// only, so no confiner or spawn is involved).
    fn skill_findings(reqs: &[HostRequirement]) -> Vec<(String, ProbeOutcome, String)> {
        let report = probe_host(reqs, None, &ChildProcessGroups::new());
        report
            .findings
            .into_iter()
            .filter(|f| f.label == "skill")
            .map(|f| (f.target.unwrap_or_default(), f.outcome, f.reason))
            .collect()
    }

    #[test]
    fn an_unresolvable_skill_fails_doctor_naming_each_tier_once() {
        // ADR-0017 §5, doctor half: an agent's `skills` name that resolves nowhere is a
        // determinate not-ready that fails the gate, through the EXACT front half `doctor`
        // uses and the real probe — and the reason names every tier it looked in, so the next
        // reader does not write the same typo. The `HostRequirement::Skill` path is
        // kind-blind, which the codex row pins: a codex agent is genuinely wired into it, not
        // silently skill-less. When `$AFKD_HOME` points at a service's OWN `.afkd/` (the flat
        // override, ADR-0075, landing on ADR-0019's namespace), the project and user tiers are
        // one path, and the declared candidates dedupe so it is named once.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let work = tempfile::tempdir().expect("tempdir");
        let afkd_home = work.path().join(".afkd");
        let elsewhere = tempfile::tempdir().expect("tempdir");
        let tier = |root: &Path| {
            root.join("skills/kanban/commenting/SKILL.md")
                .display()
                .to_string()
        };
        let manifest = tier(&afkd_home);
        let project = tier(&elsewhere.path().join(".afkd"));

        let prior = swap_afkd_home(Some(&afkd_home.display().to_string()), None);
        let claude = gather_for(&unresolved_skill_src(elsewhere.path()));
        let codex = gather_for(
            &unresolved_skill_src(elsewhere.path())
                .replace("agent(claude)", "agent(codex)")
                .replace("ai:claude", "ai:codex"),
        );
        let coincident = gather_for(&unresolved_skill_src(work.path()));
        restore_home(prior);

        for (what, reqs) in [("claude", &claude), ("codex", &codex)] {
            let findings = skill_findings(reqs);
            let [(target, outcome, reason)] = &findings[..] else {
                panic!("{what}: one declared skill ⇒ one row: {reqs:?}");
            };
            assert_eq!(target, "kanban/commenting");
            assert_eq!(*outcome, ProbeOutcome::NotReady, "{what}");
            for named in [project.as_str(), manifest.as_str(), "installed plugin"] {
                assert!(reason.contains(named), "{what}: names {named}: {reason}");
            }
            assert!(
                !probe_host(reqs, None, &ChildProcessGroups::new()).is_ready(),
                "{what}: an unresolvable skill fails the gate"
            );
        }
        let reason = &skill_findings(&coincident)[0].2;
        assert_eq!(
            reason.matches(&manifest).count(),
            1,
            "the coinciding roots are one tier, named once: {reason}"
        );
    }

    #[test]
    fn build_services_rejects_a_malformed_requires_executables() {
        // Strict-prop (ADR-0044): a present-but-broken `requires-executables` in a
        // resolved skill's manifest is a hard load fault, mapped onto the config's own
        // `InvalidSetting` (kind `skill`) — so `validate`/`doctor` fail cleanly rather
        // than silently mis-declaring. Absent-is-fine is proven by the many configs
        // that resolve skills without the field; here present-but-broken-is-fatal.
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join(".afkd").join("skills").join("broken");
        std::fs::create_dir_all(&dir).expect("skill dir");
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: broken\nrequires-executables: python3\n---\n", // no inline-list brackets
        )
        .expect("write SKILL.md");
        let src = format!(
            r#"import "afkd"; import "svc:interval"; import "ai:claude"

            a :: agent(claude) {{ skills "broken" }}

            s :: service(interval) {{
              every    1s
              work_dir "{}"
              jail     unconfined
              on_run proc(run: afkd.Run) {{
                _ = ask a("x")
              }}
            }}
            "#,
            tmp.path().display()
        );
        let cfg = load_src(&src);
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            &ProviderSettings::new(BTreeMap::new()),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("a malformed skill manifest must fail the build");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "skill"),
            "{err:?}"
        );
    }

    /// Serialises the anchor-mutating tests below: `std::env::set_var`/`remove_var`
    /// are process-global, so a test that swaps `HOME` to drive `default_config_path`
    /// must not run concurrently with another doing the same. (Mirrors xtask's
    /// `ENV_LOCK`; other tests in this binary that read the anchors via
    /// `skill_prep_for` do not depend on root 2's contents, so they are unaffected.)
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Every variable [`paths::config_dir`] & co. read (ADR-0075). A test that touches
    /// one must save and clear **all four**, or a developer with `$XDG_STATE_HOME`
    /// exported gets a different answer than CI does.
    const ANCHOR_VARS: [&str; 4] = ["AFKD_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "HOME"];

    /// afkd's **config** directory under a temp `$HOME` — `<home>/.config/afkd`
    /// (ADR-0075). Spelled once here so the fixtures below do not each re-derive the
    /// layout, and so a family move is one edit rather than thirty.
    fn config_dir_in(home: &Path) -> PathBuf {
        home.join(".config").join("afkd")
    }

    /// The user skills tier (search root 2) under a temp `$HOME` —
    /// `<home>/.config/afkd/skills` (ADR-0017 §5, ADR-0075).
    fn user_skills_in(home: &Path) -> PathBuf {
        config_dir_in(home).join(SKILLS_SUBDIR_LEAF)
    }

    /// The saved prior state of ALL FOUR anchor vars (ADR-0075), so a test that
    /// mutates them under `ENV_LOCK` can restore the global env exactly afterwards.
    struct HomeEnv {
        prior: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    /// Sets one env var to `val` (or removes it when `None`).
    fn set_or_remove(key: &str, val: Option<&str>) {
        match val {
            // SAFETY: std's environment lock orders this write against every `std::env` read
            // and every `Command` spawn. The one read it leaves unordered is hostname lookup,
            // since `getaddrinfo` reads the environment without the lock, and this test binary
            // resolves no hostname: every address its tests dial or bind is an IP literal or a
            // Unix socket. The fetch tests build their agent with no proxy, so it dials that
            // literal and nothing else. Nothing in the binary calls another C function that
            // reads the environment. `ENV_LOCK` only keeps the anchor-swapping tests from
            // interleaving their values.
            Some(v) => unsafe { std::env::set_var(key, v) },
            // SAFETY: as on the `set_var` above: no unlocked environment read, since this
            // binary resolves no hostname.
            None => unsafe { std::env::remove_var(key) },
        }
    }

    /// Saves all four anchors, **clears** all four, then applies `set` — so every test
    /// below starts from a known-empty environment rather than the developer's. Returns
    /// the prior state for [`restore_home`].
    fn swap_anchors(set: &[(&str, &str)]) -> HomeEnv {
        let prior = HomeEnv {
            prior: ANCHOR_VARS
                .iter()
                .map(|var| (*var, std::env::var_os(var)))
                .collect(),
        };
        for var in ANCHOR_VARS {
            set_or_remove(var, None);
        }
        for (var, val) in set {
            set_or_remove(var, Some(val));
        }
        prior
    }

    /// Points `$HOME` at `val` (or leaves it unset when `None`) with every other anchor
    /// cleared, so a stray `$AFKD_HOME`/`$XDG_*` in the developer's environment cannot
    /// perturb a `$HOME`-based assertion. (For the override case use
    /// [`swap_afkd_home`].)
    fn swap_home(val: Option<&str>) -> HomeEnv {
        swap_anchors(&val.map(|v| ("HOME", v)).into_iter().collect::<Vec<_>>())
    }

    /// Sets `$AFKD_HOME` to `afkd` and `$HOME` to `home` (each left unset when `None`),
    /// every other anchor cleared. Used by the precedence tests that exercise the
    /// override winning over (or falling back to) `$HOME`.
    fn swap_afkd_home(afkd: Option<&str>, home: Option<&str>) -> HomeEnv {
        let set: Vec<(&str, &str)> = afkd
            .map(|v| ("AFKD_HOME", v))
            .into_iter()
            .chain(home.map(|v| ("HOME", v)))
            .collect();
        swap_anchors(&set)
    }

    fn restore_home(prior: HomeEnv) {
        for (var, val) in prior.prior {
            match val {
                // SAFETY: as on `set_or_remove`'s `set_var`: no unlocked environment read,
                // since this binary resolves no hostname.
                Some(v) => unsafe { std::env::set_var(var, v) },
                // SAFETY: as on `set_or_remove`'s `set_var`: no unlocked environment read,
                // since this binary resolves no hostname.
                None => unsafe { std::env::remove_var(var) },
            }
        }
    }

    // --- ADR-0075: the two per-family anchors and their four-step precedence ----

    #[test]
    fn each_anchor_resolves_both_families_every_state_file_and_the_corpus() {
        // ADR-0075's two directory families and their four-step precedence, one row per
        // environment. `$AFKD_HOME` names afkd's directory ITSELF, so both families collapse
        // into it verbatim — no `afkd` leaf, no nested dot-directory, the flat shape the
        // packaged unit and the parallel e2e suite rely on — and it wins outright. Each
        // `$XDG_*_HOME` moves only ITS OWN family (appending the leaf); asserting the sibling
        // did not move is what catches a resolver reading one var for both. `$HOME` gives the
        // XDG spec's defaults. A relative or blank value counts as unset (the XDG spec
        // requires an absolute one, and a blank override must not shadow); with no anchor at
        // all there is no directory — never a relative tree dropped into the CWD.
        //
        // Per row: the default config is `<config dir>/daemon.afk`, or the structured
        // `HomeUnset` fault the CLI renders through the config banner; and all eight
        // per-daemon state files resolve under the state directory and nowhere else, the run
        // corpus moving **with** them. Four of the leaves (`claims.json`,
        // `codex-sessions.json`, `due.json`, `tally.json`) are only materialised by a real unit
        // claim, codex conversation, `run_missed` timer or completed run, so this is where
        // their placement is pinned.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let cfg = load_src(&named_service_src("alpha", "manual", ""));
        let home_config = "/home/tester/.config/afkd";
        let home_state = "/home/tester/.local/state/afkd";
        let home = ("HOME", "/home/tester");
        let rows = vec![
            (vec![home], Some(home_config), Some(home_state)),
            (
                vec![("AFKD_HOME", "/srv/x")],
                Some("/srv/x"),
                Some("/srv/x"),
            ),
            (
                vec![
                    ("AFKD_HOME", "/srv/x"),
                    ("XDG_CONFIG_HOME", "/xdg/c"),
                    ("XDG_STATE_HOME", "/xdg/s"),
                    home,
                ],
                Some("/srv/x"),
                Some("/srv/x"),
            ),
            (
                vec![("AFKD_HOME", "relative/afkd"), home],
                Some(home_config),
                Some(home_state),
            ),
            (
                vec![("AFKD_HOME", "   "), home],
                Some(home_config),
                Some(home_state),
            ),
            (
                vec![("XDG_CONFIG_HOME", "/xdg/c"), home],
                Some("/xdg/c/afkd"),
                Some(home_state),
            ),
            (
                vec![("XDG_STATE_HOME", "/xdg/s"), home],
                Some(home_config),
                Some("/xdg/s/afkd"),
            ),
            (
                vec![("XDG_STATE_HOME", "xdg/s"), home],
                Some(home_config),
                Some(home_state),
            ),
            (
                vec![("XDG_STATE_HOME", "  \t "), home],
                Some(home_config),
                Some(home_state),
            ),
            (vec![("HOME", "")], None, None),
            (vec![], None, None),
        ];
        for (anchors, config_dir, state_dir) in rows {
            let prior = swap_anchors(&anchors);
            let families = (paths::config_dir(), paths::state_dir());
            let default_config = default_config_path();
            let leaves = [
                (
                    "lock",
                    paths::state_dir().map(|d| d.join(paths::RUN_LOCK_FILENAME)),
                ),
                ("status.json", status_file_path().ok()),
                (
                    "claims.json",
                    state_path(paths::CLAIM_JOURNAL_FILENAME).ok(),
                ),
                ("due.json", state_path(paths::DUE_JOURNAL_FILENAME).ok()),
                ("tally.json", state_path(paths::RUN_TALLY_FILENAME).ok()),
                (
                    "codex-sessions.json",
                    state_path(paths::CODEX_SESSIONS_FILENAME).ok(),
                ),
                ("sock", socket_path().ok()),
                (
                    "daemon.log",
                    paths::state_dir().map(|d| d.join(paths::DAEMON_LOG_FILENAME)),
                ),
            ];
            let corpus = scratch_root(&cfg, &cfg.services[0]);
            restore_home(prior);

            let (config_dir, state_dir) =
                (config_dir.map(PathBuf::from), state_dir.map(PathBuf::from));
            assert_eq!(
                families,
                (config_dir.clone(), state_dir.clone()),
                "{anchors:?}"
            );
            match (&config_dir, default_config) {
                (Some(dir), Ok(path)) => assert_eq!(path, dir.join("daemon.afk"), "{anchors:?}"),
                (None, Err(err)) => assert!(
                    matches!(
                        err,
                        DefaultConfigPathError::HomeUnset {
                            family: Family::Config
                        }
                    ),
                    "{anchors:?}: {err:?}"
                ),
                (dir, got) => panic!("{anchors:?}: config dir {dir:?}, default config {got:?}"),
            }
            for (leaf, path) in leaves {
                assert_eq!(
                    path,
                    state_dir.as_ref().map(|dir| dir.join(leaf)),
                    "{anchors:?}: `{leaf}` resolves under the state directory"
                );
            }
            if let Some(dir) = state_dir {
                assert_eq!(corpus, dir.join("runs/alpha"), "{anchors:?}: the corpus");
            }
        }
    }

    #[test]
    fn every_home_unset_fault_names_its_directory_and_afkd_home_as_afkds_own() {
        // ADR-0075: all four `HomeUnset` faults render the SAME opening — the
        // three anchors for their family, `$AFKD_HOME` described as afkd's own
        // directory (never as a `$HOME` replacement), and the directory that could not
        // be resolved — plus their own one-clause tail. Asserted on the rendered
        // message, since that is what the operator reads on the config banner.
        let rendered: Vec<(&str, String, &str, &str)> = vec![
            (
                "default config",
                DefaultConfigPathError::HomeUnset {
                    family: Family::Config,
                }
                .to_string(),
                "$XDG_CONFIG_HOME",
                "afkd's config directory (~/.config/afkd)",
            ),
            (
                "bootstrap",
                BootstrapError::HomeUnset.to_string(),
                "$XDG_CONFIG_HOME",
                "afkd's config directory (~/.config/afkd)",
            ),
            (
                "instance lock",
                InstanceLockError::HomeUnset.to_string(),
                "$XDG_STATE_HOME",
                "afkd's state directory (~/.local/state/afkd)",
            ),
            (
                "trace",
                ReadTraceError::HomeUnset.to_string(),
                "$XDG_STATE_HOME",
                "afkd's state directory (~/.local/state/afkd)",
            ),
        ];
        for (what, message, xdg_var, directory) in rendered {
            assert!(
                message.contains("$AFKD_HOME (afkd's own directory)"),
                "{what}: $AFKD_HOME must read as afkd's OWN directory, not a $HOME \
                 replacement: {message}"
            );
            assert!(message.contains(xdg_var), "{what}: {message}");
            assert!(message.contains("$HOME"), "{what}: {message}");
            assert!(
                message.contains(directory),
                "{what}: names the directory it failed to resolve: {message}"
            );
            // No trace of the retired dotfolder survives in an operator-facing
            // message (ADR-0075).
            assert!(!message.contains(".afkd"), "{what}: {message}");
        }
        // Each still says what afkd was about to do, so the four are distinguishable.
        assert!(BootstrapError::HomeUnset
            .to_string()
            .ends_with(" to seed it"));
        assert!(InstanceLockError::HomeUnset
            .to_string()
            .ends_with(" to lock"));
        assert!(ReadTraceError::HomeUnset
            .to_string()
            .contains(" to resolve a run under its runs/"));
    }

    #[test]
    fn the_run_lock_waits_out_a_forked_childs_hold_and_refuses_a_held_one() {
        use afkd_system::fs::fork_hold::ForkedHolder;

        let dir = tempfile::TempDir::new().expect("tempdir");
        let home = dir.path().join("状態 — afkd's state");
        let lock_path = home.join(paths::RUN_LOCK_FILENAME);
        let own = Some(std::process::id());
        let first = acquire_instance_lock_at(&home, Duration::ZERO).expect("a free lock locks");
        assert_eq!(read_lock_pid(&lock_path), own, "the holder stamps its pid");

        // A spawn's child between `fork` and `exec` holds a copy of the dropped lock.
        let mut holder = ForkedHolder::fork().unwrap();
        drop(first);
        match acquire_instance_lock_at(&home, Duration::ZERO) {
            Err(InstanceLockError::AlreadyRunning { path, pid }) => {
                assert_eq!(path, lock_path);
                assert_eq!(pid, own, "the stamp still names the last holder");
            }
            other => panic!("a single try refuses while the child holds the copy: {other:?}"),
        }
        holder.let_go();
        let bound = Duration::from_secs(10);
        let second = acquire_instance_lock_at(&home, bound);
        assert!(
            second.is_ok(),
            "the relock is reached within {bound:?} once the child lets go: {second:?}"
        );

        // A lock that stays held still refuses, and only once its wait has passed.
        let wait = Duration::from_millis(100);
        let started = Instant::now();
        let rival = acquire_instance_lock_at(&home, wait);
        let waited = started.elapsed();
        assert!(
            matches!(rival, Err(InstanceLockError::AlreadyRunning { pid, .. }) if pid == own),
            "a held lock refuses: {rival:?}"
        );
        assert!(
            waited >= wait,
            "it refuses after its {wait:?} wait, not {waited:?}"
        );
    }

    // --- ADR-0020 §3/§4: the first-run bootstrap --------------------------------

    #[test]
    fn bootstrap_seeds_only_a_missing_config() {
        // The first-run bootstrap (ADR-0020 §3, ADR-0062 §3/§13, ADR-0075). A fresh home gets
        // the config directory and the embedded template, verbatim, which validates — and
        // nothing else: not the user `skills/` tier (a permanently-empty dir until something
        // puts content there), no retired `skills_system` tier, no state directory (its own
        // writers make that) and no dotfolder. It never overwrites: a second run leaves the
        // config byte-identical, a hand-made skill in the user tier survives untouched and
        // alone, a user's `rm -rf` of that tier sticks, and an existing config — even
        // sentinel content — is never clobbered. A genuine I/O failure aborts with a
        // structured error naming the offending path, in its Display too.
        let home = tempfile::TempDir::new().expect("tempdir");
        let config_dir = config_dir_in(home.path());
        let config = config_dir.join("daemon.afk");
        let skills = config_dir.join(SKILLS_SUBDIR_LEAF);
        bootstrap_into(&config_dir).expect("fresh bootstrap succeeds");
        assert_eq!(
            std::fs::read_to_string(&config).expect("read config"),
            CONFIG_TEMPLATE,
            "the seeded config is the embedded template verbatim"
        );
        validate(&config, &ProviderRegistry::builtin()).expect("the seeded template validates");
        for absent in [
            skills.clone(),
            config_dir.join("skills_system"),
            home.path().join(".local/state/afkd"),
            home.path().join(".afkd"),
        ] {
            assert!(
                !absent.exists(),
                "the bootstrap created {}",
                absent.display()
            );
        }

        let mine = skills.join("mine");
        std::fs::create_dir_all(&mine).expect("plant a user skill");
        std::fs::write(mine.join("SKILL.md"), "do not touch").expect("plant");
        bootstrap_into(&config_dir).expect("second bootstrap");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), CONFIG_TEMPLATE);
        assert_eq!(
            std::fs::read_to_string(mine.join("SKILL.md")).unwrap(),
            "do not touch"
        );
        let entries: Vec<_> = std::fs::read_dir(&skills)
            .expect("read skills/")
            .map(|e| e.expect("dir entry").file_name())
            .collect();
        assert_eq!(
            entries,
            ["mine"],
            "the bootstrap adds nothing to the user tier"
        );
        std::fs::remove_dir_all(&skills).expect("the user deletes the tier");
        bootstrap_into(&config_dir).expect("third bootstrap");
        assert!(!skills.exists(), "a deleted skills tier is not recreated");

        let edited = tempfile::TempDir::new().expect("tempdir");
        let edited_dir = config_dir_in(edited.path());
        std::fs::create_dir_all(&edited_dir).expect("mk the config dir");
        std::fs::write(edited_dir.join("daemon.afk"), "# my own edited config\n").expect("write");
        bootstrap_into(&edited_dir).expect("bootstrap over an existing config");
        assert_eq!(
            std::fs::read_to_string(edited_dir.join("daemon.afk")).unwrap(),
            "# my own edited config\n",
            "the user's config is untouched"
        );

        let blocked = tempfile::TempDir::new().expect("tempdir");
        let blocked_dir = config_dir_in(blocked.path());
        std::fs::create_dir_all(blocked.path().join(".config")).expect("mk ~/.config");
        std::fs::write(&blocked_dir, "i am a file, not a dir").expect("block the config dir");
        let err = bootstrap_into(&blocked_dir).expect_err("bootstrap must fail");
        let BootstrapError::Io { path, .. } = &err else {
            panic!("expected a structured Io error, got {err:?}");
        };
        assert!(path.starts_with(&blocked_dir), "{}", path.display());
        assert!(
            err.to_string().contains(&path.display().to_string()),
            "{err}"
        );
    }

    // --- ADR-0028 cold reload: build_reload + confiner-presence guard ----------

    /// A shared-lane config: one declaration reached three ways — bare from inside its
    /// own package, qualified from outside with a place, and qualified with none at all —
    /// carrying all three levels and two weights between them. The lowering stores every
    /// reference resolved, so the app must key its registry on one string and hand all three
    /// services one slot while each keeps its own place. `declaration` is the queue's.
    fn shared_lane_config(declaration: &str, unqueued: bool) -> [(&'static str, String); 2] {
        let unqueued = if unqueued {
            "unqueued :: service(interval) {\n  every 1s\n  work_dir \"/repo\"\n  \
                 on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n"
        } else {
            ""
        };
        [
            (
                "daemon.afk",
                format!(
                    r#"import "afkd"; import "svc:interval"

                    import "ops"

                    b :: service(interval) {{
                      every    1s
                      work_dir "/repo"
                      queue    ops.heavy(priority=Low, weight=3)
                      on_run proc(run: afkd.Run) {{
                        $ true
                      }}
                    }}

                    plain :: service(interval) {{
                      every    1s
                      work_dir "/repo"
                      queue    ops.heavy
                      on_run proc(run: afkd.Run) {{
                        $ true
                      }}
                    }}
                    {unqueued}"#
                ),
            ),
            (
                "ops/ops.afk",
                format!(
                    r#"import "afkd"; import "svc:interval"

                    {declaration}

                    a :: service(interval) {{
                      every    1s
                      work_dir "/repo"
                      queue    heavy(priority=High)
                      on_run proc(run: afkd.Run) {{
                        $ true
                      }}
                    }}
                    "#
                ),
            ),
        ]
    }

    #[test]
    fn each_service_carries_its_own_level_onto_the_one_shared_lane() {
        // At **run time**, not only at load: a bare reference from inside the
        // package and a qualified one from outside resolve to `ops.heavy`, and that is only
        // worth anything if they then land on the same `Arc<QueueSlot>` — pointer identity is
        // the exclusion (the trap the `in_sandbox` registry falls into is resolving at load
        // and looking the *written* name up at run time). The place, level and weight, survives
        // load → build and lands on the `Lane` the engine gates on, *without* splitting the
        // lane. The registry is keyed on the resolved name alone, so `High`, `Low` and a
        // level-less `Normal` are three places in one line — which is the only arrangement in
        // which a priority means anything at all.
        let (_dir, path) = write_tree(&shared_lane_config("heavy :: queue", true));
        let config = load(&path, &ProviderRegistry::builtin()).expect("loads");
        let services = build_services(
            &ProviderRegistry::builtin(),
            &config,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            &ProviderSettings::new(BTreeMap::new()),
            None,
            None,
            LogFormat::Console,
        )
        .expect("builds");

        let lane_of = |name: &str| {
            services
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("no service `{name}`"))
                .queue
                .clone()
                .unwrap_or_else(|| panic!("`{name}` names a lane"))
        };
        for (name, expected, weight) in [
            ("ops.a", QueuePriority::High, 1),
            ("b", QueuePriority::Low, 3),
            ("plain", QueuePriority::Normal, 1),
        ] {
            let lane = lane_of(name);
            assert_eq!(lane.place().priority, expected, "`{name}`'s level");
            assert_eq!(lane.place().weight.get(), weight, "`{name}`'s weight");
            assert_eq!(lane.member(), name, "`{name}`'s member");
            assert_eq!(lane.name(), "ops.heavy", "`{name}`'s lane");
            assert!(
                Arc::ptr_eq(lane.slot(), lane_of("ops.a").slot()),
                "`{name}` was given a lane of its own instead of the shared one"
            );
        }
        assert!(
            services
                .iter()
                .find(|s| s.name == "unqueued")
                .is_some_and(|s| s.queue.is_none()),
            "a service naming no queue carries no lane"
        );
    }

    #[test]
    fn build_services_does_not_move_a_live_lane_but_build_first_applies_it() {
        // Where the declared capacity is applied, pinned as a seam rather than as a value.
        // `build_reload` builds against the **retained** registry, so applying inside the
        // build would move a live lane for a reload that is later refused or that fails
        // to load — which is exactly the "a failed or refused reload leaves the lane
        // alone" half of the contract, proved structurally: the only two appliers are
        // `build_first` and the reload's applied arm.
        // The shared lane declared three runs wide: the same three services, the same
        // levels, so the only difference is the declaration's `capacity`.
        let (_dir, path) = write_tree(&shared_lane_config("heavy :: queue { capacity 3 }", false));
        let config = load(&path, &ProviderRegistry::builtin()).expect("loads");

        let retained = QueueRegistry::new();
        build_services(
            &ProviderRegistry::builtin(),
            &config,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &retained,
            &ProviderSettings::new(BTreeMap::new()),
            None,
            None,
            LogFormat::Console,
        )
        .expect("builds");
        assert_eq!(
            retained.slot("ops.heavy").capacity(),
            1,
            "a build moved a live lane"
        );

        let queues = match build_first(
            &ProviderRegistry::builtin(),
            &config,
            select_confiner(&config),
            None,
            None,
            LogFormat::Console,
            MemoryCeilings::undetected(),
        )
        .expect("first build")
        {
            FirstBuild::Ready { queues, .. } => queues,
            FirstBuild::Refused(why) => panic!("unexpected refusal: {why}"),
        };
        assert_eq!(
            queues.slot("ops.heavy").capacity(),
            3,
            "boot never applied the declared capacity"
        );
    }

    #[test]
    fn a_booted_daemons_table_holds_a_configurations_qualified_imports() {
        use afkd_engine::action::PluginCalls;
        use afkd_engine::context::{RunContext, RunToken};
        use afkd_plugin_host::plugincall::PluginCallAdapter;

        // Nothing is installed, so a call that gets past the import check faults on that.
        let config = Config {
            plugin_imports: vec!["develop/@acme/kanban".to_owned()],
            ..Config::default()
        };
        let providers = ProviderRegistry::builtin();
        let FirstBuild::Ready {
            provider_settings, ..
        } = build_first(
            &providers,
            &config,
            select_confiner(&config),
            None,
            None,
            LogFormat::Console,
            MemoryCeilings::undetected(),
        )
        .expect("first build")
        else {
            panic!("the boot was refused");
        };
        let adapter = PluginCallAdapter::new(
            &providers.plugins,
            Arc::clone(&provider_settings),
            ChildProcessGroups::new(),
        );
        let call = |service: &str, configuration: &str| {
            let record = RunContext::new("/work", "/scratch/run-1", RunToken::new("run-1"))
                .with_service(service)
                .with_configuration(configuration);
            adapter.call_jailed("@acme/kanban", "note", Vec::new(), &record, &record)
        };
        assert_eq!(
            call("develop/builder", "develop"),
            Err("@acme/kanban.note: no installed plugin @acme/kanban declares actions".to_owned()),
            "`develop` imports it"
        );
        assert_eq!(
            call("ops/builder", "ops"),
            Err(
                "@acme/kanban.note: this scope's configuration imports no plugin @acme/kanban"
                    .to_owned()
            ),
            "`ops` does not"
        );

        // A reload's table replaces what a jailed call is resolved against.
        provider_settings.apply_imports(std::collections::BTreeSet::from([
            "ops/@acme/kanban".to_owned()
        ]));
        assert!(call("develop/builder", "develop")
            .expect_err("dropped")
            .contains("imports no plugin"));
        assert!(call("ops/builder", "ops")
            .expect_err("added")
            .contains("declares actions"));
    }

    #[test]
    fn a_cold_reload_reuses_the_same_queue_slot() {
        // The registry is retained across generations exactly as `active_runs` and
        // the chokepoint are. A second registry would mint a second `ops.heavy`, and
        // the reloaded service would run alongside the very service it declared it must
        // never overlap — so the property asserted is pointer identity, not a race.
        let (_dir, path) = write_tree(&shared_lane_config("heavy :: queue", true));
        let config = load(&path, &ProviderRegistry::builtin()).expect("loads");
        let (queues, first) = match build_first(
            &ProviderRegistry::builtin(),
            &config,
            select_confiner(&config),
            None,
            None,
            LogFormat::Console,
            MemoryCeilings::undetected(),
        )
        .expect("first build")
        {
            FirstBuild::Ready {
                queues, services, ..
            } => (queues, services),
            FirstBuild::Refused(why) => panic!("unexpected refusal: {why}"),
        };
        let before = first
            .iter()
            .find(|s| s.name == "ops.a")
            .and_then(|s| s.queue.clone())
            .expect("`ops.a` names a lane");

        let reloaded = match build_reload(
            &ProviderRegistry::builtin(),
            &path,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &queues,
            &ProviderSettings::new(BTreeMap::new()),
            None,
            None,
            LogFormat::Console,
        )
        .expect("reload builds")
        {
            ReloadBuild::Ready { services, .. } => services,
            ReloadBuild::Refused(why) => panic!("unexpected refusal: {why}"),
        };
        let after = reloaded
            .iter()
            .find(|s| s.name == "b")
            .and_then(|s| s.queue.clone())
            .expect("`b` names a lane");
        assert!(
            Arc::ptr_eq(before.slot(), after.slot()),
            "a cold reload must re-derive the SAME lane, not mint a rival"
        );
    }

    #[test]
    fn build_reload_builds_a_config_that_breaks_a_lint_rule() {
        // A lint finding never keeps a config from running: a queue paused at capacity 0, in
        // a file of main beside the entry file, builds Ready.
        let (_dir, path) = write_tree(&[
            ("daemon.afk", service_src("interval", "every 1s")),
            ("queues.afk", "hold :: queue { capacity 0 }\n".to_owned()),
        ]);
        match build_reload(
            &ProviderRegistry::builtin(),
            &path,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            &ProviderSettings::new(BTreeMap::new()),
            None,
            None,
            LogFormat::Console,
        )
        .expect("loads + builds")
        {
            ReloadBuild::Ready { services, .. } => assert_eq!(services.len(), 1),
            ReloadBuild::Refused(why) => panic!("unexpected refusal: {why}"),
        }
    }

    #[test]
    fn build_reload_refuses_a_confinement_the_chokepoint_cannot_honour() {
        // The reload-time confiner-presence guard (ADR-0028 cold reload). A reload that newly
        // needs a confiner the running chokepoint was started without is REFUSED — either the
        // unhonourable-sandbox refusal (no bwrap) or the confiner-presence one — so last-good
        // is untouched. An unconfined reload on a confiner chokepoint is honourable (the empty
        // policy composes to identity), and a sandboxed one builds exactly when a backend is
        // available on this host, since selection probes it.
        let sandboxed = r#"import "afkd"; import "svc:interval"

            repo_only :: jail { network []; read_write [ "/repo" ] }

            s :: service(interval) {
              every    1s
              work_dir "/repo"
              jail     repo_only
              on_run proc(run: afkd.Run) {
                $ true
              }
            }
            "#
        .to_owned();
        let unconfined = service_src("interval", "every 1s");
        let bwrap = || ChildProcessGroups::with_confiner(confinement::bwrap_confiner());
        for (what, groups, src, ready) in [
            (
                "a sandbox on no confiner",
                ChildProcessGroups::new(),
                &sandboxed,
                false,
            ),
            ("no sandbox on a confiner", bwrap(), &unconfined, true),
            (
                "a sandbox on a confiner",
                bwrap(),
                &sandboxed,
                bwrap_available(),
            ),
        ] {
            let (_dir, path) = write_tree(&[("daemon.afk", src.clone())]);
            let build = build_reload(
                &ProviderRegistry::builtin(),
                &path,
                &groups,
                &ActiveRuns::new(),
                &QueueRegistry::new(),
                &ProviderSettings::new(BTreeMap::new()),
                None,
                None,
                LogFormat::Console,
            )
            .expect("loads");
            assert_eq!(matches!(build, ReloadBuild::Ready { .. }), ready, "{what}");
        }
    }

    // --- ADR-0082: kinds resolved from an installed plugin manifest ---------------

    /// A realistic provider manifest for the wiring tests: a unit-driven main trigger
    /// with two required credentials, a `list` filter and a duration-typed poll interval,
    /// plus a worker kind with a duration of its own.
    fn plugin_manifest() -> &'static str {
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
  name = "every"
  type = "duration"

  [[kind.setting]]
  name = "label"
  type = "list[str]"

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" } ]

[[kind]]
name = "bot"
role = "worker"

  [[kind.setting]]
  name = "think_time"
  type = "duration"
"#
    }

    #[test]
    fn installed_cards_every_manifest_fault_and_strict_refuses_on_the_first() {
        // ADR-0082: one discovery walk, two verdicts, so the constructors cannot drift into
        // disagreeing about what is wrong — only about how many say so. `installed()` locates
        // each fault at its manifest path (the `Finding` shape the CLI splices ahead of
        // `validate_report`'s own errors), path-located so the card renders the bare path and
        // never a `:0`, and the plugins that DID load still resolve beside it.
        // `installed_strict()` is the same walk, first-fault: daemon start, `doctor` and the
        // run path refuse where `validate` cards them all.
        let _guard = ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let home = tempfile::tempdir().expect("tempdir");
        let root = config_dir_in(home.path()).join(paths::PLUGINS_SUBDIR_LEAF);
        for (name, proto) in [("linear", 2), ("aa", 3), ("zed", 4)] {
            std::fs::create_dir_all(root.join(name)).expect("plugin dir");
            std::fs::write(
                root.join(name)
                    .join(afkd_plugin_host::plugins::MANIFEST_FILENAME),
                plugin_manifest()
                    .replacen("name = \"linear\"", &format!("name = \"{name}\""), 1)
                    .replace("proto = 2", &format!("proto = {proto}")),
            )
            .expect("manifest");
        }
        let prior = swap_home(Some(&home.path().display().to_string()));
        let (providers, findings) = ProviderRegistry::installed();
        let strict = ProviderRegistry::installed_strict();
        restore_home(prior);

        let manifest = |name: &str| {
            root.join(name)
                .join(afkd_plugin_host::plugins::MANIFEST_FILENAME)
        };
        assert_eq!(
            findings.iter().map(|f| f.file.clone()).collect::<Vec<_>>(),
            [manifest("aa"), manifest("zed")],
            "validate cards every one"
        );
        for finding in &findings {
            assert!(
                matches!(&finding.error, ConfigError::PluginManifest { .. }),
                "{:?}",
                finding.error
            );
            assert_eq!(finding.error.line(), None);
        }
        assert!(
            providers.trigger("@local/linear.linear").is_some(),
            "the good plugin still loads beside the broken ones"
        );
        match strict {
            Err(ConfigError::PluginManifest { path, problem }) => {
                assert_eq!(path, manifest("aa"));
                assert_eq!(
                    problem,
                    "declares plugin protocol 3; this afkd speaks plugin protocol 2"
                );
            }
            Err(other) => panic!("expected a PluginManifest fault, got {other:?}"),
            Ok(_) => panic!("installed_strict must refuse a broken manifest"),
        }
    }

    #[test]
    fn splicing_puts_manifest_faults_ahead_of_the_configs_own() {
        // The ordering rule, at the one place it lives: the plugin tier is part of the
        // environment the config is read in, so "this manifest is broken" precedes "this
        // config names a kind nobody provides" — which is very often its consequence.
        let mut report = ValidationReport {
            errors: vec![Finding {
                file: PathBuf::from("/etc/afkd.conf"),
                error: ConfigError::UnknownKind {
                    role: "trigger".to_owned(),
                    suggestion: None,
                    kind: "linear".to_owned(),
                    line: 3,
                },
            }],
            lints: Vec::new(),
            stopped_early: false,
            files: Vec::new(),
        };
        let manifest = PathBuf::from("/home/ops/.config/afkd/plugins/linear/afkd-plugin.toml");
        splice_manifest_faults(
            &mut report,
            vec![Finding {
                file: manifest.clone(),
                error: ConfigError::PluginManifest {
                    path: manifest.clone(),
                    problem: "declares plugin protocol 3; this afkd speaks plugin protocol 2"
                        .to_owned(),
                },
            }],
        );
        assert_eq!(
            report
                .errors
                .iter()
                .map(|f| f.file.clone())
                .collect::<Vec<_>>(),
            vec![manifest, PathBuf::from("/etc/afkd.conf")]
        );
    }

    /// The keyless-gate refusal speaks the language: the only source of a `@{run:thread}` in a
    /// setting is `session=Per_Item`, so the message names that session, never the
    /// internal session-key template it lowers to.
    #[test]
    fn a_per_item_session_under_a_keyless_trigger_names_the_written_session() {
        use afkd_lang::SettingsEntry;

        let agent = Agent {
            name: "reviewer".to_owned(),
            configuration: None,
            namespace: String::new(),
            line: 2,
            file: PathBuf::new(),
            worker_kind: "claude".to_owned(),
            timeout: Duration::from_secs(1),
            skills: Vec::new(),
            settings: SettingsTree::from_entries(vec![SettingsEntry {
                key: "session".to_owned(),
                line: 3,
                value: Some(SettingsValue::Scalar("@{run:thread}".to_owned())),
                block: None,
            }]),
            plugin_settings: Vec::new(),
            reply: None,
            tools: Vec::new(),
            declared: None,
        };
        let mut errors = Vec::new();
        collect_claim_refs(&agent.settings, &agent, "daily", &mut errors);

        let [error] = errors.as_slice() else {
            panic!("one fault per offending atom, got {errors:?}");
        };
        assert!(
            matches!(error, ConfigError::InvalidSetting { key, line: 3, .. } if key == "session"),
            "{error:?}"
        );
        let text = error.to_string();
        assert!(text.contains("a `Per_Item` session"), "{text}");
        assert!(text.contains("the `daily` trigger claims none"), "{text}");
        assert!(text.contains("drop `session=Per_Item`"), "{text}");
        assert!(!text.contains("run:thread"), "{text}");
    }

    /// §7.5: a send to a session continues that session, so a claim-less service that only
    /// opens sessions with a `Per_Item` agent, bare and parenthesised, keyed and not,
    /// builds: the keyless gate counts no `@{run:thread}` it never resolves.
    #[test]
    fn a_claimless_service_that_only_opens_a_per_item_agents_session_validates() {
        let src = format!(
            "{}; import \"ai:claude\"\n\n\
             groomer :: agent(claude) {{ session Per_Item }}\n\n\
             nightly :: service(daily) {{\n  at [ \"09:00\" ]\n  jail unconfined\n  \
             on_run proc(run: afkd.Run) {{\n    \
             chat := claude.session(groomer)\n    \
             _ = ask chat(\"groom the board — 日本\")\n    \
             keyed := claude.session((groomer), key=\"nightly «board»\")\n    \
             _ = ask keyed(\"again\\nover two lines\")\n  }}\n}}\n",
            testconfig::kind_imports("daily")
        );
        let (_dir, entry) = write_tree(&[("daemon.afk", src)]);
        let report = validate_report(&entry, &ProviderRegistry::builtin());
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }

    #[test]
    fn a_trees_errors_print_by_file_then_line() {
        // The load finds `zeta` before `alpha` (import order), and in `alpha` a resolver
        // error on line 3 before a lexer error on line 1: the card reads alpha 1, alpha 3,
        // the entry file, then zeta.
        let (dir, entry) = write_tree(&[
            (
                "daemon.afk",
                "import \"zeta\"\nimport \"alpha\"\n\nENTRY :: nope_main\n",
            ),
            ("zeta/z.afk", "ZETA :: nope_z\n"),
            ("alpha/a.afk", "# 媒体\n\nALPHA :: nope_a\n"),
        ]);
        let report = validate_report(&entry, &ProviderRegistry::builtin());
        let at = |rel: &str, line: usize| format!("{}:{line}", dir.path().join(rel).display());
        let found: Vec<String> = report.errors.iter().map(Finding::location).collect();
        let index = |loc: String| found.iter().position(|f| *f == loc).expect("found");
        assert!(
            index(at("zeta/z.afk", 1)) < index(at("alpha/a.afk", 1)),
            "the load finds zeta first, so the card's order is its own: {found:#?}"
        );
        let root = entry.display().to_string();
        let card = validate_card(&root, &report);
        let locs: Vec<&str> = card.rows.iter().map(|row| row.loc.as_str()).collect();
        assert_eq!(
            locs,
            [
                at("alpha/a.afk", 1),
                at("alpha/a.afk", 3),
                at("daemon.afk", 4),
                at("zeta/z.afk", 1),
            ],
            "{:#?}",
            card.rows
        );
    }

    #[test]
    fn groups_are_packages_and_main_is_top_level() {
        // The e2e's tree: `main` importing `tools`.
        let entry =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../cli/tests/fixtures/tree/daemon.afk");
        let config = load(entry, &ProviderRegistry::builtin()).expect("loads");
        let groups: Vec<(&str, &str)> = config
            .services
            .iter()
            .map(|s| (s.name.as_str(), s.group.as_str()))
            .collect();
        assert_eq!(groups, [("hello", ""), ("tools.beat", "tools")]);
    }

    #[test]
    fn a_daemon_block_feeds_runs_dir_and_bind() {
        use afkd_plugin_host::testutil::DAEMON_AFK;

        use crate::host::{parse_tcp_endpoint, AuthPolicy};

        let daemon = |block: &str| {
            let (dir, entry) = write_tree(&[(
                "daemon.afk",
                &format!("{DAEMON_AFK}\ndaemon {{\n{block}}}\n"),
            )]);
            let config = load(&entry, &ProviderRegistry::builtin())
                .unwrap_or_else(|e| panic!("`{block}` loads: {e}"));
            (dir, entry, config)
        };
        let (_dir, entry, config) = daemon(
            "  runs_dir \"/srv/afkd runs/日本\"\n  listen   \"127.0.0.1:8788\"\n  password \"s3cret ✓\"\n",
        );
        assert_eq!(
            runs_base(&config, None, Path::new("/srv")),
            Path::new("/srv/afkd runs/日本")
        );
        let bind = config.bind.as_ref().expect("a bind block");
        let endpoint = parse_tcp_endpoint(bind, &entry).expect("the endpoint parses");
        assert_eq!(
            endpoint.listen,
            "127.0.0.1:8788".parse().expect("an address")
        );
        assert!(matches!(&endpoint.auth, AuthPolicy::Password(p) if &**p == "s3cret ✓"));

        let (_dir, entry, config) = daemon("  listen \"127.0.0.1:8788\"\n  password nil\n");
        let bind = config.bind.as_ref().expect("a bind block");
        let endpoint = parse_tcp_endpoint(bind, &entry).expect("the endpoint parses");
        assert!(matches!(endpoint.auth, AuthPolicy::Open));
        assert!(config.runs_dir.is_none());
    }

    #[test]
    fn a_services_env_and_sandbox_cover_its_trigger_hooks() {
        // A service's `env` and `jail` cover every slot it has (reference §10.2): its
        // trigger hooks are confined by its jail exactly as `init`/`cleanup` are, and
        // run with its env baseline, which `ServiceRunner::context_for` merges for every
        // body (`context_for_builds_each_runs_context`). The sandbox lists no
        // scratch dir and still binds it read-write.
        let (_dir, entry, plugins) = afkd_plugin_host::testutil::installed_tree(&[
            (
                "daemon.afk",
                r#"import "afkd"

import "@acme/kanban"

work_jail :: jail {
  read_only [ "/usr/", "/etc/" ]
  network   []
}

develop :: service(kanban) {
  board   "Sprint — 監視"
  env     { HOOK_TAG: "hook ✓ 日本" }
  jail    work_jail
  on_claim proc(card: kanban.Card) {
    $ echo "claimed $HOOK_TAG"
  }
  on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    $ echo "done $HOOK_TAG"
  }
  on_park proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    $ echo "parked $HOOK_TAG"
  }
  on_fail proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    $ echo "failed $HOOK_TAG"
  }
  on_run proc(run: afkd.Run, card: kanban.Card) {
    $ make
  }
}
"#,
            ),
            ("plugins/@examples/web_ui.afk", "token \"s3cret — 日本\"\n"),
        ]);
        let outcome = configload::collecting(&entry, &plugins, agents());
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        let config = outcome.config.expect("the config lowers");
        let develop = config
            .services
            .iter()
            .find(|s| s.name == "develop")
            .expect("develop");
        let env: Vec<(&str, &str)> = develop
            .env
            .iter()
            .map(|b| (b.name.as_str(), b.value.as_str()))
            .collect();
        assert_eq!(env, [("HOOK_TAG", "hook ✓ 日本")]);

        let hooks = service_hooks(develop);
        let names: Vec<&str> = hooks.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["on_claim", "on_done", "on_park", "on_fail"]);
        for ((name, body), written) in hooks.iter().zip(&develop.hooks) {
            assert!(
                body.sandbox() == Some("work_jail") && body.code() == written.body.as_deref(),
                "{name} runs inside the service's sandbox: {body:?}",
            );
        }
        let jail = config
            .sandboxes
            .iter()
            .find(|s| s.name == "work_jail")
            .expect("work_jail");
        assert_eq!(
            jail.policy.list("read_write"),
            ["@{run:scratch_dir}"],
            "the run's scratch dir, which the sandbox never listed"
        );
    }

    #[test]
    fn a_compiled_in_kinds_on_fail_is_the_supervisors_and_a_plugin_kinds_is_its_spines() {
        // A compiled-in kind's `on_fail`, confined by the service's jail, is run by the
        // supervisor's bracket after each faulted run. A plugin kind's, its own or the
        // generic one, reaches its spine through `service_hooks` and is never the
        // supervised service's, or it would run twice.
        let (_dir, entry, plugins) = afkd_plugin_host::testutil::installed_tree(&[
            (
                "daemon.afk",
                r#"import "afkd"; import "svc:interval"

import "@acme/kanban"

work_jail :: jail {
  read_only [ "/usr/", "/etc/" ]
  network   []
}

nightly :: service(interval) {
  every 1h
  jail  work_jail
  on_run proc(run: afkd.Run) {
    $ make
  }
  on_fail proc(run: afkd.Run, outcome: afkd.Outcome) {
    $ echo "failed: #{run.id}"
  }
}

quiet :: service(interval) {
  every 1h
  on_run proc(run: afkd.Run) {
    $ make
  }
}

develop :: service(kanban) {
  board   "Sprint — 監視"
  jail    work_jail
  on_fail proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    $ echo "failed: #{run.id}"
  }
  on_run proc(run: afkd.Run, card: kanban.Card) {
    $ make
  }
}
"#,
            ),
            ("plugins/@examples/web_ui.afk", "token \"s3cret — 日本\"\n"),
        ]);
        let outcome = configload::collecting(&entry, &plugins, agents());
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        let config = outcome.config.expect("the config lowers");
        let providers = ProviderRegistry::with_plugins(plugins);
        let named = |name: &str| {
            config
                .services
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("no service `{name}`"))
        };

        let nightly = service_on_fail(named("nightly"), &providers);
        let written = named("nightly")
            .hooks
            .iter()
            .find(|hook| hook.name == "on_fail")
            .and_then(|hook| hook.body.as_deref());
        assert!(written.is_some());
        assert_eq!(nightly.code(), written, "the written code");
        assert_eq!(nightly.sandbox(), Some("work_jail"), "confined as init is");
        assert!(service_on_fail(named("quiet"), &providers).is_empty());
        assert!(
            service_on_fail(named("develop"), &providers).is_empty(),
            "a plugin kind's spine runs it"
        );
        assert!(
            service_hooks(named("develop"))
                .iter()
                .any(|(name, body)| name == "on_fail" && !body.is_empty()),
            "and gets it from service_hooks"
        );

        let services = build_services(
            &providers,
            &config,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            &ProviderSettings::new(BTreeMap::new()),
            None,
            None,
            LogFormat::Console,
        )
        .expect("builds");
        let built = |name: &str| {
            services
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("no built service `{name}`"))
        };
        assert_eq!(built("nightly").on_fail, nightly);
        assert!(built("quiet").on_fail.is_empty());
        assert!(built("develop").on_fail.is_empty());
    }
}
