//! Orchestration the binary drives, with no terminal styling.
//!
//! This crate wraps configuration loading ([`load`]), exposes an iterator-based
//! [`service_plan`] of the descriptive lines the run mode prints, implements the
//! run-mode refusal path ([`plan_run`]), and defines the [`Outcome`] enum the
//! binary maps to process exit codes — so exit policy is testable without a
//! process.
//!
//! **`afkd-app` is the deliberate façade the binary talks to, and the one
//! vendor-aware composition root** (ADR-0006 §6). It is the single place the CLI
//! reaches the domain (the binary depends only on this crate and reaches config
//! types through the [`afkd_config`] re-export), and the single place that
//! names Claude and Trello: it holds the **provider registry** mapping a
//! `worker_kind`/`trigger_kind` to its provider, validates every agent and
//! trigger through that provider at wiring time (a bad vendor setting becomes a
//! [`ConfigError::InvalidSetting`], surfaced through the same banner as a syntax
//! fault, before any service runs), builds a vendor-blind **worker router** plus
//! one supervised service per service, and runs the engine
//! [`Supervisor`](afkd_engine::supervisor::Supervisor). It only wires — no engine
//! control-flow logic lives here.
//!
//! **A new vendor in 3 steps** — and *none* of them touches `config` or `engine`
//! (the one-way DAG physically forbids it):
//! 1. **Write a provider crate** implementing [`afkd_engine::worker::Worker`]
//!    (a worker) or [`afkd_engine::trigger::Trigger`] (a trigger). It owns all
//!    of that vendor's vocabulary, validates its own slice of the generic
//!    [`SettingsTree`], and exposes a `WORKER_KIND` / `TRIGGER_KIND` token.
//! 2. **Depend on it here** — one path line in this crate's `Cargo.toml`.
//! 3. **Register it** — one `insert` in `ProviderRegistry::builtin`, mapping its
//!    kind token to its factory.
//!
//! That is the whole change; the core never learns the vendor exists, and the
//! `worker_kind`/`trigger_kind` it stored as an opaque string now resolves.

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::collections::{HashMap, HashSet};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use afkd_config::{
    name_segment, Agent, AgentOverride, Config, ConfigError, ConfigLoader, ConfigWarning, Finding,
    Guard, LoadOutcome, Sandbox, Service, SettingsSchema, SettingsTree, SettingsValue, SkillOrigin,
    Step, StripSpans, Workflow,
};
use afkd_engine::active_runs::ActiveRuns;
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::readiness::HostRequirement;
use afkd_engine::run_ref;
use afkd_engine::sandbox::{SandboxPolicy, SandboxStack};
use afkd_engine::supervisor::{Shutdown, SupervisedService};
use afkd_engine::worker::Worker;
use afkd_sandbox::Confiner;
use afkd_system::service::ScratchPolicy;
use afkd_system::{
    probe_host, ChildProcessGroups, LinePrefix, ServiceDef, ServiceRunner, SystemClock,
    SystemLogClock,
};

mod bootstrap;
pub use bootstrap::{bootstrap_home, BootstrapError};

mod unpack;
pub use unpack::{unpack_skills, UnpackReport, UnpackSkillsError};

mod paths;
pub use paths::{default_config_path, DefaultConfigPathError};
// The home/config-path vocabulary moved to the sibling `paths` module; the staying
// callers (`skill_prep_for`) and `mod tests` keep naming these three by bare name.
// `CONFIG_FILENAME` is reached only from `paths` and `bootstrap`, so it is not
// imported here.
use paths::{home_dir, AFKD_HOME_SUBDIR, SKILLS_SUBDIR_LEAF};

mod factories;
// The vendor factory-wiring concern moved to the sibling `factories` module; the
// staying callers (`build_services`, `build_service`) and `mod tests` keep naming
// its items by bare name. Nothing here is part of the crate's public API.
use factories::{build_worker_router, BuiltTrigger, ProviderRegistry, ServiceCtx};

mod confinement;
pub use confinement::{
    bwrap_available, select_confiner, ConfinementUnavailable, ConfinerSelection,
};

mod daemonlog;
pub(crate) use daemonlog::DaemonLog;

mod headless;
pub use headless::run_headless;

mod atomic;

mod status;
pub use status::{now_ms, render_status, StatusReport};

mod claims;
pub(crate) use claims::set_claim_journal;
pub use claims::FileClaimJournal;

mod keepalive;

mod endpoint;

mod host;

mod top;
pub use top::{run_top, trace_to_engine};

mod tracefile;
pub use tracefile::{render_run_tree, TraceReadError, TRACE_RENDER_WIDTH};

/// The on-attach run backfill: a local `afkd top` seeds each service's tree/peek/log from its
/// latest persisted run on disk (ADR-0068/ADR-0063).
mod backfill;
/// The `run.log` tail reader — the log sibling of [`tracefile`], read on a local attach.
mod logfile;

pub mod proto;

pub use afkd_config;
pub use afkd_engine::worker;

// The host-readiness report types (ADR-0014 §8) the CLI renders. Re-exported from
// the system side so the binary reaches them through this one façade, the same way
// it reaches every other domain type (ADR-0006 §6).
pub use afkd_system::{ProbeFinding, ProbeOutcome, ReadinessReport};

// --- ADR-0044: skill host-executable doctor probe ------------------------------

/// The skill frontmatter key naming a skill's required host executables (ADR-0044),
/// duplicated here (a local call-site constant, like the bootstrap's `SKILL.md`
/// marker) so a malformed value maps onto the config's own `InvalidSetting` banner
/// under the right key label.
const SKILL_REQUIRES_EXECUTABLES_KEY: &str = "requires-executables";

/// The benign probe arguments a skill-declared executable is verified with
/// (ADR-0044): `python3`/`git` are resolve-and-run checked via `--version`, reusing
/// the existing [`HostRequirement::Executable`] semantics — no version floor.
const SKILL_PROBE_ARG: &str = "--version";

/// The default worker kind used when an agent names none. Sourced from the Claude
/// provider so the core stores no vendor token (ADR-0006 §6, superseding
/// ADR-0004 §7).
pub const DEFAULT_WORKER_KIND: &str = afkd_claude::WORKER_KIND;

/// The relative skills subdir under the **project root** — search root 1
/// (ADR-0017 §5): a project-local directory afkd **searches** for named skills
/// if it is present. Whether the project commits anything there is the project's
/// choice; this is not afkd-owned, required, or written — afkd only reads it
/// (ADR-0019 §4, consistent with §2's read/write split). A call-site constant so
/// the spelling lives in one place rather than being repeated inline.
const PROJECT_SKILLS_SUBDIR: &str = ".afkd/skills";

/// The `.afkd/runs` leaf appended to the *default* runs anchor (ADR-0050 §2/§6b): the
/// persistent `<anchor>/.afkd/runs/<service-name>/` under which each fire's per-run dir
/// (which holds its `run.log`) is created. The default anchor is the afkd home (so runs
/// collect under `<home>/.afkd/runs/` rather than scattering across each service's
/// `work_dir`); a top-level `runs_dir` directive overrides the whole base wholesale
/// (used verbatim, without this leaf) — see [`runs_base`]. In the default case
/// `.afkd/runs` is a named peer of `.afkd/worktrees/` (`WORKTREE_DIR`, ADR-0019),
/// covered by the same `.afkd/` ignore line. Replaces the old ephemeral
/// `temp_dir()/afkd/<service>` anchor so a finished run's workspace and transcript
/// survive on disk.
const RUNS_SUBDIR: &str = ".afkd/runs";

/// The `afkd/runs` leaf appended to the **OS temp dir** for a `persist_runs false`
/// service's *ephemeral* per-service scratch base — the pre-ADR-0050 anchor, restored
/// for the opt-out only (see [`ephemeral_scratch_root`]). Deliberately un-dotted and
/// distinct from [`RUNS_SUBDIR`]: nothing under temp is a project tree, so there is no
/// `.afkd/` ignore line to align with.
const TEMP_RUNS_SUBDIR: &str = "afkd/runs";

/// The built-in interval trigger's kind (registered against
/// [`engine::IntervalTrigger`](afkd_engine::trigger::IntervalTrigger) so even
/// the built-in is wired uniformly through the registry — no special case).
const INTERVAL_KIND: &str = "interval";

/// The built-in `daily` wall-clock trigger's kind (ADR-0016 §2). Core, not a
/// vendor — registered next to [`INTERVAL_KIND`].
const DAILY_KIND: &str = "daily";

/// The built-in `hourly` wall-clock trigger's kind (ADR-0016 §2). Core, not a
/// vendor — registered next to [`INTERVAL_KIND`].
const HOURLY_KIND: &str = "hourly";

/// The built-in `monthly` wall-clock trigger's kind (ADR-0048). Core, not a
/// vendor — registered next to [`INTERVAL_KIND`].
const MONTHLY_KIND: &str = "monthly";

/// The built-in `fswatch` filesystem trigger's kind (ADR-0016 §2/§6). Core, not a
/// vendor — registered next to [`INTERVAL_KIND`]. The watch *library* lives only in
/// `afkd-system`; this name matches the engine-native `FsWatch` seam.
const FSWATCH_KIND: &str = "fswatch";

/// The built-in `webhook` doorbell trigger's kind (ADR-0055): a service that fires when an
/// authenticated inbound request for its secret `id` arrives. Core, not a vendor —
/// registered next to [`INTERVAL_KIND`]. The HTTP *server* lives only in `afkd-system`
/// (over `tiny_http`); this name is the engine-native `webhook`.
const WEBHOOK_KIND: &str = "webhook";

/// The built-in `none` trigger's kind: a service with **no native trigger source** that
/// fires **only** on the operator's `t` key (no schedule, no poll). Core, not a vendor —
/// registered next to [`INTERVAL_KIND`]. Its factory sets `built.manual`, which the
/// run-naming layer reads to stamp the on-demand `-m` signal (ADR-0050 §6a).
const NONE_KIND: &str = "none";

/// Load and validate the configuration rooted at `path` from the filesystem.
///
/// A missing or unreadable main file surfaces as a structured
/// [`ConfigError::ReadMainConfig`] (ADR-0002/0003), not as a generic error.
///
/// The run/reload chokepoint (`cli::run_mode → load`, `build_reload → load`): it
/// pairs the shared [`load_returning`] body with [`emit_config_warnings`], so any
/// non-fatal [`ConfigWarning`] the load raises (currently deprecated `service`-key
/// spellings) is printed to stderr **here** as a plain per-warning line. The
/// diagnostics surfaces load through the same body but choose their own presentation:
/// both `validate` and `doctor` **return** their warnings for the CLI to present —
/// `validate` *cards* them, `doctor` prints them as one block ahead of the host section
/// — so this `load` stays the emitting path for `run`/reload without double-printing on
/// either. The warning is non-fatal by construction: it rides only the `Ok` path, then
/// the `Config` is returned unchanged.
pub fn load(path: impl AsRef<Path>) -> Result<Config, ConfigError> {
    let (config, warnings) = load_returning(path)?;
    emit_config_warnings(&warnings);
    Ok(config)
}

/// Load and validate the configuration at `path`, **returning** any non-fatal
/// [`ConfigWarning`]s the load raised rather than emitting them.
///
/// The one load body [`load`] and [`load_and_build`] share. [`load`] pairs it with
/// [`emit_config_warnings`] (the run/reload chokepoint's stderr behaviour, unchanged);
/// the diagnostics surfaces (`validate`, `doctor`) instead return their warnings so the
/// CLI presents them once without a double print — `validate` cards them, `doctor`
/// prints them ahead of the host section. Splitting emission from loading is what keeps
/// a single load path while letting each surface choose how to surface a warning.
fn load_returning(path: impl AsRef<Path>) -> Result<(Config, Vec<ConfigWarning>), ConfigError> {
    ConfigLoader::builder()
        .root(path.as_ref().to_path_buf())
        .load_with_warnings()
}

/// Emit each non-fatal [`ConfigWarning`] to stderr, one line apiece, using the same
/// plain-`eprintln!` stderr idiom as the app's other operator notices (`notify`, a
/// [`FirstBuild::Refused`] refusal). The canonical wording lives in the config layer
/// ([`ConfigWarning`]'s `Display`); the app only prints it.
fn emit_config_warnings(warnings: &[ConfigWarning]) {
    for warning in warnings {
        eprintln!("{warning}");
    }
}

/// Load and validate the configuration at `path` through **both** layers — the
/// load-time check (`afkd-config`: lex → grammar → resolve includes →
/// `validate`) and the wire-time construction (`build_services`: the worker
/// router and per-service trigger providers, plus the hermetic sandbox-policy
/// check) — then **discard** the built runtime and return.
///
/// This is the run path **minus the supervisor** (ADR-0010): it reuses the exact
/// construction [`run_headless`] reaches (`build_services`), so the two stay in
/// lock-step and a fault the binary would hit at start-up is caught here first —
/// `UnknownKind`, `InvalidSetting`, a bad sandbox key, a missing trigger — all
/// surfaced as a structured [`ConfigError`].
///
/// **Hermetic by contract** (ADR-0010 §Hermeticity): this does no network, no
/// process spawn, no credential requirement, and no filesystem mutation. It holds
/// because every provider factory is pure at construction (it validates and
/// stores settings, deferring all I/O to run-time) and because confinement
/// selection — the one part of the run that probes the environment — is **not**
/// reached: it lives in `build_first`, never in `build_services`, so `validate` builds
/// over a plain (unconfined) [`ChildProcessGroups`] adapter that is constructed
/// and dropped without ever spawning. The build-time skill-executable collection
/// (ADR-0044) **reads** each service's resolved skill manifests to fold their
/// declared host executables into the requirements — read-only (no spawn, no
/// network, no mutation, no staging), so the "no mutation" contract still holds
/// (config load already reads the tree).
///
/// The supervisor is never started; the built services are dropped on return.
///
/// Named `validate` to mirror the `validate` command word, paired with
/// [`run_headless`] as the two public command backends (ADR-0010).
///
/// Returns the non-fatal [`ConfigWarning`]s the load raised (currently deprecated
/// `service`-key spellings) **without emitting them** — the CLI's `validate` surface
/// *cards* them (glyph, `path:line` column alignment, and a verdict/caveat summary),
/// so emitting here too would double-print. Callers that only care whether the config
/// is well-formed can discard the `Ok` value.
pub fn validate(path: impl AsRef<Path>) -> Result<Vec<ConfigWarning>, ConfigError> {
    let (_services, warnings) = load_and_build(path)?;
    Ok(warnings)
}

/// The accumulating result the CLI's `validate` command renders: every located
/// [`Finding`] (errors) and [`ConfigWarning`] the load raised, plus whether a fatal
/// bail cut the scan short (so the verdict flags `stopped early` and the count is not
/// exhaustive).
pub struct ValidationReport {
    /// Every accumulated fault, located in its source file, in discovery order.
    pub errors: Vec<Finding>,
    /// Non-fatal warnings the load raised, in discovery order.
    pub warnings: Vec<ConfigWarning>,
    /// Whether a fatal fault cut the scan short before EOF.
    pub stopped_early: bool,
    /// The config files the load read — the root and its `include` closure, in discovery
    /// order. **Not exhaustive when `stopped_early`** (see [`LoadOutcome::files`]), so a
    /// caller must not present it as full coverage of the closure.
    pub files: Vec<PathBuf>,
}

/// The `validate` **surface** (the sibling of [`validate`], called **only** by the
/// CLI's `validate` command): load the config in collecting mode, and — only when the
/// config layer is otherwise clean — run the wiring pass in accumulating mode too,
/// returning every finding for the CLI to render as one aligned card.
///
/// The layering is deliberate: config-layer faults and wiring-layer faults are never
/// mixed in one run. Wiring is reached only on a config that lowered cleanly (a wiring
/// fault on a structurally-broken config is noise the user cannot act on until the
/// structure is fixed), and a fatal/parse bail returns immediately without wiring.
/// Unlike [`validate`], a missing main file is a *finding* here (not the run-path
/// banner), so `validate` can render it as the same aligned card.
pub fn validate_report(path: impl AsRef<Path>) -> ValidationReport {
    let path = path.as_ref();
    let outcome: LoadOutcome = ConfigLoader::builder()
        .root(path.to_path_buf())
        .load_collecting();

    // Config-layer faults (parse + semantic), or a fatal bail: return them; the wiring
    // pass is not attempted over an incomplete config.
    if !outcome.errors.is_empty() || outcome.stopped_early || outcome.config.is_none() {
        return ValidationReport {
            errors: outcome.errors,
            warnings: outcome.warnings,
            stopped_early: outcome.stopped_early,
            files: outcome.files,
        };
    }

    // The config lowered cleanly ⇒ run the wiring pass, accumulating its own faults and
    // the worker warnings (an unrecognized `model`), each already stamped with `path`.
    let config = outcome.config.unwrap_or_default();
    let (errors, worker_warnings) = collect_wiring_errors(&config, path);
    let mut warnings = outcome.warnings;
    warnings.extend(worker_warnings);
    ValidationReport {
        errors,
        warnings,
        stopped_early: false,
        files: outcome.files,
    }
}

/// Accumulate the **wiring-layer** faults of an otherwise-clean [`Config`]: the
/// shared worker router, each defined sandbox policy, and the **per-service trigger**
/// build (where a trigger `UnknownKind` and a provider `InvalidSetting` — incl. the
/// `trigger trello { }` cred hole — surface).
/// Each fault is caught and collected so several surface together (AC H); the shared
/// [`build_worker_router`] is driven first-`Err` (D4 — a deliberate narrowing over the
/// one router; no AC forces two independent worker faults). Findings are stamped with
/// the root config path.
///
/// Also returns the non-fatal [`ConfigWarning`]s raised here: the worker build's
/// (an unrecognized `model`), the trigger factories' (a `monthly` overshoot), and the
/// unbundled-`skills` notes ([`collect_unbundled_skill_warnings`]). This is the one
/// seam that both **produces** them and knows the root config `path`, so it stamps
/// that path onto each here — a warning cannot leave unstamped. `validate_report`
/// merges them into the report's warnings for every CLI surface to present.
fn collect_wiring_errors(config: &Config, path: &Path) -> (Vec<Finding>, Vec<ConfigWarning>) {
    let mut errors: Vec<ConfigError> = Vec::new();
    let mut warnings: Vec<ConfigWarning> = Vec::new();
    let providers = ProviderRegistry::builtin();
    let agents = resolved_agents(config);
    // A plain, unconfined chokepoint: construction never spawns (ADR-0010).
    let process_groups = ChildProcessGroups::new();

    // The shared worker router is first-`Err` (D4): its one failure is one finding. On
    // success it yields the worker warnings — stamp each with the root config `path`
    // (the vendor crate left `file` empty) so it renders a usable `path:line`.
    match build_worker_router(&providers, &agents, &process_groups) {
        Ok((_router, _reqs, worker_warnings)) => warnings.extend(
            worker_warnings
                .into_iter()
                .map(|w| w.with_source_file(path.to_path_buf())),
        ),
        Err(e) => errors.push(e),
    }
    // Each defined sandbox policy's load-time well-formedness (ADR-0011 §6).
    let registry = sandbox_registry(&config.sandboxes);
    let all_stack = SandboxStack(registry.iter().map(|(_, p)| p.clone()).collect());
    if let Err(err) = afkd_sandbox::validate(&all_stack) {
        errors.push(ConfigError::InvalidSetting {
            kind: "sandbox".to_string(),
            key: "sandbox".to_string(),
            line: err.line(),
            problem: err.message().to_string(),
        });
    }
    // The per-service trigger build — where a provider `InvalidSetting` (e.g. a
    // credential-less `trigger trello { }`) surfaces. Each service is independent, so
    // one bad trigger does not mask another.
    for service in &config.services {
        match build_service_trigger(&providers, config, service, &process_groups) {
            Ok(built) => {
                // Stamp each trigger warning with the root config `path` (the factory left
                // `file` empty), exactly as the worker warnings are stamped above, so a
                // `monthly` overshoot renders a usable `path:line` (ADR-0048).
                warnings.extend(
                    built
                        .warnings
                        .into_iter()
                        .map(|w| w.with_source_file(path.to_path_buf())),
                );
                // The keyless-gate join (ADR-0067): a `@{run:thread}` in a worker setting
                // of an agent this service can run is a hard fault when the trigger claims
                // no unit — a keyless service has no thread. Only run it for a claim-less
                // trigger; under a claim-bearing one the reference is legal here.
                if !built.provides_thread {
                    errors.extend(thread_ref_errors(config, service, &service.trigger.kind));
                }
            }
            Err(e) => errors.push(e),
        }
    }

    // Each declared `skills` name the compiled-in embed does not carry (ADR-0017 §5) —
    // a note, not a fault: only `doctor` may stat the physical roots that could still
    // supply it. Stamped with the root config `path` like the warnings above (the
    // collector, being hermetic, knows no path). Hermetic itself: it reads the lowered
    // config and the compiled-in embed, never the filesystem.
    warnings.extend(
        collect_unbundled_skill_warnings(config)
            .into_iter()
            .map(|w| w.with_source_file(path.to_path_buf())),
    );

    let findings = errors
        .into_iter()
        .map(|error| Finding {
            file: path.to_path_buf(),
            error,
        })
        .collect();
    (findings, warnings)
}

/// Build **only** one service's trigger provider (the fault-bearing per-service wiring
/// step, factored out of [`build_service`] so `validate`'s accumulating pass and the
/// run path cannot drift): look the kind up (an unknown one is [`ConfigError::UnknownKind`])
/// and construct it from its settings (a bad setting is [`ConfigError::InvalidSetting`]),
/// **returning the whole [`BuiltTrigger`]** — its non-fatal [`ConfigWarning`]s (today a
/// `monthly` overshoot, ADR-0048) with an empty `file` for the caller to stamp, plus its
/// `provides_thread` capability flag the caller's keyless-gate check reads. Hermetic — a
/// minimal, never-emitting context.
fn build_service_trigger(
    providers: &ProviderRegistry,
    config: &Config,
    service: &Service,
    process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let kind = service.trigger.kind.clone();
    let factory = providers
        .trigger(&kind)
        .ok_or_else(|| ConfigError::UnknownKind {
            role: "trigger".to_string(),
            suggestion: afkd_config::nearest_keyword(&kind, &providers.trigger_kinds()),
            kind: kind.clone(),
            line: service.trigger.line,
        })?;
    let ctx = ServiceCtx {
        root: service.root.clone(),
        scratch_root: scratch_root(config, service),
        service_name: service.name.clone(),
        sink: SupervisedService::stdio_sink(),
        report: afkd_engine::report::ReportHandle::noop(),
        // The hermetic `validate`/`doctor` warning-collection path constructs the
        // trigger only to read its warnings, never fires: a default naming clock and no
        // file-log tee (ADR-0050).
        naming_clock: Arc::new(afkd_engine::logclock::EpochLogClock),
        run_log: None,
        trace_sink: None,
        // Hermetic: a `webhook` trigger here uses a detached source and never binds a
        // socket (ADR-0055) — the same never-fire posture as `run_log: None`.
        webhook_bind: false,
    };
    factory(&service.trigger.settings, &ctx, process_groups)
}

/// The keyless-gate join (ADR-0067): every `@{run:thread}` reference in a worker
/// setting of an agent `service` can actually run, when `service`'s trigger claims no
/// unit (`kind` is one of the seven keyless kinds). Such a reference names a claimed
/// unit that a keyless service does not have, so it is a hard `path:line` fault — one
/// per offending atom.
///
/// The reachable agents come from the same `[init, on_trigger, cleanup]` walk
/// [`effective_def`] makes; the reference is detected beside the `@{run:…}` grammar via
/// [`run_ref::mentions_pre_run`], never a raw string scan. The const pass leaves
/// `@{run:…}` literal, so the reference survives verbatim into `agent.settings`.
fn thread_ref_errors(config: &Config, service: &Service, kind: &str) -> Vec<ConfigError> {
    let mut refs = ReachableRefs::default();
    let mut seen_workflows: Vec<&str> = Vec::new();
    for body in [&service.init, &service.on_trigger, &service.cleanup] {
        collect_reachable_refs(body, config, &mut refs, &mut seen_workflows);
    }
    let mut errors = Vec::new();
    for name in &refs.agents {
        let Some(agent) = config.agents.iter().find(|a| &a.name == name) else {
            continue;
        };
        collect_thread_refs(&agent.settings, agent, kind, &mut errors);
    }
    errors
}

/// Walk `settings` (recursing into any nested block, defensively — worker settings are
/// flat today) for a `@{run:thread}` reference in any scalar or list atom, pushing one
/// [`ConfigError::InvalidSetting`] per offender. `kind` is the claim-less trigger kind,
/// folded into the message; the error's own `kind` is the **worker** kind (this is an
/// invalid worker setting).
fn collect_thread_refs(
    settings: &SettingsTree,
    agent: &Agent,
    kind: &str,
    errors: &mut Vec<ConfigError>,
) {
    for entry in settings.entries() {
        let atoms: &[String] = match &entry.value {
            Some(SettingsValue::Scalar(s)) => std::slice::from_ref(s),
            Some(SettingsValue::List(items)) => items,
            None => &[],
        };
        if atoms.iter().any(|a| run_ref::mentions_pre_run(a)) {
            errors.push(ConfigError::InvalidSetting {
                kind: agent.worker_kind.clone(),
                key: entry.key.clone(),
                line: entry.line,
                problem: format!(
                    "`@{{run:thread}}` names the claimed unit, but the `{kind}` trigger \
                     claims none — a keyless service has no thread; use a constant key \
                     (one conversation forever) or remove the reference"
                ),
            });
        }
        if let Some(block) = &entry.block {
            collect_thread_refs(block, agent, kind, errors);
        }
    }
}

/// The shared front-half both [`validate`] and [`doctor`] drive: load the config
/// (via [`load_returning`], **without** emitting warnings) and construct it through
/// `build_services`, returning the built services paired with the load's non-fatal
/// [`ConfigWarning`]s (or the structured [`ConfigError`] the first failing layer
/// raises).
///
/// Factored out so `validate` and `doctor` reuse the ADR-0010 load + construct
/// path **verbatim** — there is one construction path, not two copies that could
/// drift, and `doctor` builds the graph exactly **once**. This front-half does not
/// emit: `validate` cards the returned warnings, while `doctor` **discards** them here
/// and prints its warning block from the CLI's own up-front `validate_report` gate
/// instead (so nothing double-prints). `validate` discards the services; `doctor` walks
/// the returned graph reading each node's stored host-readiness requirement data
/// (ADR-0014 §3/§7) before the construction is dropped.
///
/// **Hermetic by contract** (ADR-0010 §Hermeticity): no network, no process
/// spawn, no credential requirement, no filesystem mutation. It holds because
/// every provider factory is pure at construction (it validates and stores
/// settings, deferring all I/O to run-time) and because confinement selection —
/// the one part of the run that probes the environment — is **not** reached: it
/// lives in `build_first`, never in `build_services`, so this builds over a plain
/// (unconfined) [`ChildProcessGroups`] adapter that is constructed and dropped
/// without ever spawning. `build_services`'s ADR-0044 skill-executable collection
/// **reads** the resolved skill manifests (read-only — no spawn, no network, no
/// mutation, no staging) at build time, so `doctor` sees the declared host
/// executables while the hermeticity contract is preserved.
fn load_and_build(
    path: impl AsRef<Path>,
) -> Result<(Vec<SupervisedService>, Vec<ConfigWarning>), ConfigError> {
    // Load **without** emitting warnings: `validate` returns them for the CLI to card
    // and `doctor` emits them itself, so this shared front-half must not print (a
    // `load` here would double-print on both surfaces).
    let (config, warnings) = load_returning(path)?;
    // A plain, unconfined chokepoint: construction never spawns, so no backend is
    // needed or probed (confiner selection is a RUN-time concern, ADR-0010/0011).
    let process_groups = ChildProcessGroups::new();
    // Drive both validation layers and return the built services with the warnings.
    let services = build_services(
        &config,
        &process_groups,
        &ActiveRuns::new(),
        None,
        None,
        LogFormat::Console,
    )?;
    Ok((services, warnings))
}

/// Host-readiness diagnosis (ADR-0014): `doctor` is **`validate` plus a readiness
/// pass** — it answers the question `validate` deliberately cannot, *"can this
/// host actually run this config?"* (ADR-0014 §2).
///
/// `doctor(config) = load(config)? → build_services(config)? → probe(host)? → report`
/// versus `validate(config) = load(config)? → build_services(config)? → drop`
/// (ADR-0014 §2). It reuses `validate`'s exact load + construct front-half
/// (`load_and_build`) — a config that fails to construct **short-circuits**
/// through the existing [`ConfigError`] path (exit 1) and the host is never
/// probed, because the set of probes is undefined until construction succeeds
/// and readiness is meaningless for a config that is not well-formed
/// (ADR-0014 §3).
///
/// It then selects the platform confinement backend (`probe_confiner`) and drives
/// the system-side probe executor ([`afkd_system::probe_host`]) against the real
/// machine, returning a structured [`ReadinessReport`] (host-ready ⇒ exit 0,
/// not-ready/indeterminate ⇒ exit 3, ADR-0014 §6/§8). Collect-all: every probe runs
/// and every gap is reported in one pass.
///
/// The return type carries that verdict (reshaped from Slice A's `()`); a config
/// that fails to construct still short-circuits through the [`ConfigError`] path
/// (exit 1) and the host is **never** probed (ADR-0014 §3) — the set of probes is
/// undefined until construction succeeds.
pub fn doctor(path: impl AsRef<Path>) -> Result<ReadinessReport, ConfigError> {
    // Front-half: construct the config exactly ONCE via the shared `validate` path
    // (`load_and_build`). An invalid config short-circuits here with the structured
    // ConfigError and the host is never probed (ADR-0014 §3). Then walk the built
    // graph, reading each node's stored host-requirement DATA (gathered at build
    // time from the standalone `DeclaresHostNeeds` impls + composed sandbox stacks).
    let (services, _warnings) = load_and_build(path)?;
    // `doctor` no longer emits warnings here: the CLI prints ALL validation warnings
    // (config-layer + worker) as one block ahead of the host section, sourced from the
    // up-front `validate_report` gate it already ran. Emitting here would interleave a
    // config-layer warning mid-probe and double-print it, so this stays silent.
    let requirements = gather_host_requirements(&services);
    // Readiness pass: select the platform backend the sandbox probe dry-runs
    // against, then drive the system-side executor over every declaration. A fresh
    // unconfined chokepoint serves the executable probes' benign spawns.
    let confiner = probe_confiner();
    let process_groups = ChildProcessGroups::new();
    Ok(probe_host(
        &requirements,
        confiner.as_deref(),
        &process_groups,
    ))
}

///
/// This is a pure, OS-free walk over `SupervisedService::host_requirements` — the
/// data each node captured at build time from its worker's standalone
/// [`DeclaresHostNeeds`](afkd_engine::readiness::DeclaresHostNeeds) declaration
/// and its composed **sandbox** stack. `doctor` reads it generically, naming no
/// construct by kind and downcasting no `dyn Worker`: a node with no host need
/// carries an empty list (its constructs simply did not implement the trait), and
/// triggers (interval, Trello) contribute nothing — their only dependency is the
/// network, out of scope (ADR-0014 §4) — so `doctor` stays silent about them.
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

/// The platform confinement backend the sandbox readiness probe dry-runs against
/// (ADR-0014 §7), or `None` when this platform has no backend. Reuses the existing
/// ADR-0011 §6/§8 platform selection ([`bwrap_available`]) — the **same** decision
/// `run` makes — so `doctor` surfaces, ahead of time, the precise fail-closed
/// condition `run` would otherwise hit at the spawn chokepoint (ADR-0014 §7). It
/// names a backend only here, the one vendor-aware composition root, exactly as
/// [`select_confiner`] does.
fn probe_confiner() -> Option<Box<dyn Confiner>> {
    if bwrap_available() {
        Some(Box::new(afkd_bwrap::BwrapConfiner))
    } else {
        None
    }
}

/// One descriptive line the run mode prints for a configured service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceDescription {
    /// The service's name.
    pub name: String,
    /// The kind of trigger that fires the service (`interval` / `trello` / …),
    /// read from the generic trigger shell.
    pub trigger_kind: String,
    /// The working location the service runs in.
    pub working_location: PathBuf,
}

/// Iterate the configured services as descriptive lines, lazily (no pre-built
/// `Vec`), in configuration order.
pub fn service_plan(config: &Config) -> impl Iterator<Item = ServiceDescription> + '_ {
    config.services.iter().map(|svc| ServiceDescription {
        name: svc.name.clone(),
        trigger_kind: svc.trigger.kind.clone(),
        working_location: svc.root.clone(),
    })
}

/// What the run mode should do for a loaded configuration.
///
/// The concurrent supervisor that drives `Worker`s is out of scope for this
/// slice; this models only the deterministic decision the binary renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunPlan {
    /// No runnable service is configured: the run mode refuses (a failure).
    NoService,
    /// Services to describe (and, in a later slice, supervise concurrently).
    Describe(Vec<ServiceDescription>),
}

/// Decide the run-mode plan: refuse when no service is configured, otherwise
/// describe the services to run.
pub fn plan_run(config: &Config) -> RunPlan {
    let services: Vec<ServiceDescription> = service_plan(config).collect();
    if services.is_empty() {
        RunPlan::NoService
    } else {
        RunPlan::Describe(services)
    }
}

/// A borrowed per-service log-sink factory (ADR-0027): given a service name, mint that
/// service's [`LogSink`](afkd_engine::log::LogSink) in place of the console default.
/// Threaded through the service-build path, but **no caller passes `Some` today**: the
/// capturing in-process front-end it was introduced for is gone (ADR-0060 [D3]), leaving
/// the supervised headless run and the hermetic `validate`/`doctor` build, both of which
/// pass `None` and so leave every service on the console `StdioSink` — which
/// `validate`/`doctor` construct and drop without ever emitting.
pub(crate) type SinkFor<'a> = &'a dyn Fn(&str) -> Arc<dyn afkd_engine::log::LogSink>;

/// How a **headless** run renders each service's log line (ADR-0059). Chosen by the
/// `--log-format` flag and threaded to the sink construction. Inert on the hermetic
/// `validate`/`doctor` build, which constructs its sinks and drops them without ever
/// emitting (a `Some` [`SinkFor`] factory would also win over it, but no caller passes
/// one).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogFormat {
    /// The human-readable console stream `yymmdd hh:mm:ss.sss [service] [TAG] msg`
    /// (the default) — the byte-for-byte console the `StdioSink` always produced.
    #[default]
    Console,
    /// One JSON object per line on stdout — `{"ts","service","stream","message"}` —
    /// for journald/Loki ingestion. The `[service]` label is dropped from the message
    /// (it is a field); tags stay inline in `message`.
    Json,
}

/// The first-build outcome (ADR-0028): the selected chokepoint paired with the
/// constructed services (so [`run_headless`] can retain a recipe map for cold reload),
/// or a fail-closed refusal message.
pub(crate) enum FirstBuild {
    /// The chokepoint and the services were built.
    Ready {
        /// The shared process-group chokepoint the supervisor spawns through — the
        /// **same** Arc a later cold reload builds against and a forced `kill_all` runs
        /// on (so reloaded children never outlive a `Q`).
        process_groups: Arc<ChildProcessGroups>,
        /// The shared service → active-run-token registry the supervisor's Force arm
        /// reads to SIGKILL a wedged service's in-flight child group (ADR-0026). Minted
        /// here — the single production mint point, exactly as `process_groups` is — and
        /// handed BOTH to every built service (which registers its fires into it) AND to
        /// the Supervisor (which reads it), so the write and read sides are the same Arc.
        /// A cold reload builds a reload-added service against this **same** retained Arc.
        active_runs: Arc<ActiveRuns>,
        /// The constructed services (one supervised loop per service).
        services: Vec<SupervisedService>,
    },
    /// A declared sandbox cannot be honored on this host (ADR-0011 §5).
    Refused(String),
}

/// Select the chokepoint for `config` and construct its services through it
/// (ADR-0028), returning **both** so [`run_headless`] can keep a recipe map for
/// cold reload. This is the chokepoint-selection + `build_services` core that
/// [`run_headless`] reaches at start-up (with a real console sink) and that the
/// hermetic `validate`/`doctor` build reaches with a `None` sink, factored so the
/// reload retention and the start-up build cannot drift.
pub(crate) fn build_first(
    config: &Config,
    sink_for: Option<SinkFor>,
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
    format: LogFormat,
) -> Result<FirstBuild, ConfigError> {
    let process_groups = match select_confiner(config) {
        // No sandbox declared anywhere ⇒ the chokepoint needs no backend.
        ConfinerSelection::Unconfined => ChildProcessGroups::new(),
        // A backend was selected: install it so every policy-carrying spawn is
        // confined (one stateless confiner serves all).
        ConfinerSelection::Confiner(confiner) => ChildProcessGroups::with_confiner(confiner),
        ConfinerSelection::Refused(why) => return Ok(FirstBuild::Refused(why.message())),
    };
    // Mint the shared active-run registry the same way (and place) as the chokepoint: one
    // production mint point, handed to every runner below and returned for the Supervisor.
    let active_runs = ActiveRuns::new();
    let services = build_services(
        config,
        &process_groups,
        &active_runs,
        sink_for,
        reporter,
        format,
    )?;
    Ok(FirstBuild::Ready {
        process_groups,
        active_runs,
        services,
    })
}

// --- ADR-0028 cold reload: the reload build path + pure reconcile ------------

/// The outcome of a cold-reload build (ADR-0028): either the freshly loaded
/// [`Config`] paired with its confined + log-wired services (the start-up build path
/// reused verbatim), or a **refusal** the daemon narrates (`{why} - previous config
/// still active`, also broadcast to attached clients) while keeping the last-good
/// config-of-record untouched.
pub(crate) enum ReloadBuild {
    /// The reload loaded and constructed: the new config-of-record plus the built
    /// services (to be reconciled against the running set and inserted/restarted).
    Ready {
        /// The freshly loaded config (the new config-of-record). Boxed to keep the
        /// enum's variants size-balanced — `Config` is large, `Refused` is a bare
        /// `String` — so the whole `ReloadBuild` isn't sized to the big variant.
        config: Box<Config>,
        /// The constructed services, built against the **retained** chokepoint.
        services: Vec<SupervisedService>,
    },
    /// The reload cannot be honored — an unhonorable sandbox on this host, or a reload
    /// that newly needs confinement the running chokepoint lacks (ADR-0011 §6/§7). The
    /// message is surfaced as a footer flash; nothing running is touched (keep-last-good).
    Refused(String),
}

/// The reload-time message when a reload **newly requires** sandbox confinement that
/// the running chokepoint was not started with (ADR-0028, Feedback #1).
fn reload_needs_confiner_message() -> String {
    "this reload now requires sandbox confinement, but afkd was started without a \
     confiner installed; restart afkd to adopt it (a confiner cannot be hot-swapped \
     onto a running supervisor - keeping the previous configuration)"
        .to_string()
}

/// Build a cold reload (ADR-0028): load the config at `path`, **reconcile its
/// confinement need against the running chokepoint**, and — when honorable — construct
/// the services through the **same** `build_services` start-up path
/// (`validate`/`run`/`run_headless` all reach), against the **retained** chokepoint
/// `process_groups`.
///
/// **Why the retained chokepoint, not a fresh one:** a forced shutdown calls `kill_all`
/// on the chokepoint passed to `Supervisor::run`. Reloaded services must spawn through
/// that **same** chokepoint or their children would survive a `Q`, so the reload builds
/// against the retained `Arc`. The **same** argument holds for `active_runs` (ADR-0026):
/// a reload-added/replaced service must register its fires into the **same** long-lived
/// registry the Supervisor's Force arm reads, or a force-stop of that service would find
/// no token and fail to kill its child — so the retained `active_runs` Arc threads through
/// here too, exactly as `process_groups` does.
///
/// **The confiner-presence guard (Feedback #1):** the chokepoint's confiner is baked in
/// at construction. `select_confiner` on the new config is reconciled against
/// [`ChildProcessGroups::has_confiner`]:
/// - `Refused(why)` → [`ReloadBuild::Refused`] (an unhonorable sandbox on this host).
/// - `Confiner(_)` but the chokepoint has **no** confiner installed → refuse at reload
///   time (a confiner cannot be hot-swapped, [`reload_needs_confiner_message`]).
/// - `Unconfined`, or `Confiner(_)` with a confiner installed → honorable; build.
///
/// The freshly-selected confiner is inspected for presence only and dropped — every
/// spawn still goes through the retained chokepoint (confiner-*kind* hot-swap is out of
/// scope for Phase 1).
pub(crate) fn build_reload(
    path: impl AsRef<Path>,
    process_groups: &Arc<ChildProcessGroups>,
    active_runs: &Arc<ActiveRuns>,
    sink_for: Option<SinkFor>,
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
    format: LogFormat,
) -> Result<ReloadBuild, ConfigError> {
    let config = load(path)?;
    match select_confiner(&config) {
        // An unhonorable sandbox on this host: refuse, keep last-good.
        ConfinerSelection::Refused(why) => Ok(ReloadBuild::Refused(why.message())),
        // The reload now needs a confiner the running chokepoint was not started with:
        // refuse at reload time rather than half-apply (Feedback #1).
        ConfinerSelection::Confiner(_) if !process_groups.has_confiner() => {
            Ok(ReloadBuild::Refused(reload_needs_confiner_message()))
        }
        // Honorable: unconfined (empty policy composes to identity on any chokepoint),
        // or confinement that the installed confiner can enforce. Build through the
        // shared start-up path so the reload gate and the start-up gate cannot drift.
        ConfinerSelection::Unconfined | ConfinerSelection::Confiner(_) => {
            let services = build_services(
                &config,
                process_groups,
                active_runs,
                sink_for,
                reporter,
                format,
            )?;
            Ok(ReloadBuild::Ready {
                config: Box::new(config),
                services,
            })
        }
    }
}

/// The app-held **config-of-record** (ADR-0028): the last-good [`Config`] plus the
/// shared orphan stash. Held by [`run_headless`] for the length of the run; swapped on a
/// successful reload.
#[derive(Default)]
pub(crate) struct ConfigOfRecord {
    /// The last-good loaded config (the reconcile baseline).
    pub config: Config,
    /// The orphan stash, **shared** with the host's `BroadcastReporter` so the reload path
    /// and an orphan's stop edge mutate the same map. Never swapped (only
    /// [`install`](OrphanStash::install)ed into), or the reporter would hold a detached
    /// half of the config-of-record.
    pub orphan_defs: Arc<OrphanStash>,
}

/// The [`EffectiveDef`] of every service this session **orphaned** and that is still
/// running, keyed by name: the baseline a re-adopt compares against, so a service cut
/// and pasted back verbatim reports the drift it actually has (ADR-0028 amendment).
///
/// Invariant, re-established by [`reconcile`] on every reload: a name is in here iff it
/// is (a) absent from `config` and (b) still running. An adopted id, a dead orphan, and
/// an id that returns while stopped all leave — the stash cannot grow across reloads.
/// A name also leaves the moment its instance **stops**, out of band from any reload
/// ([`release`](Self::release)): that is the edge the host turns into a live card drop
/// (ADR-0028 amendment), so a stopped orphan leaves nothing for the next reload to prune.
///
/// Shared (`Arc`) between the reload path and the host's reporter, hence the interior
/// mutability: the two write from different threads, and a stash the reporter could not
/// reach would be a second orphan-truth.
#[derive(Default)]
pub(crate) struct OrphanStash(std::sync::Mutex<HashMap<String, EffectiveDef>>);

impl OrphanStash {
    /// A stash pre-filled with `defs`. The run itself starts empty and only ever
    /// [`install`](Self::install)s, so this is the tests' way of standing a
    /// config-of-record up mid-sequence.
    #[cfg(test)]
    pub(crate) fn new(defs: HashMap<String, EffectiveDef>) -> Self {
        Self(std::sync::Mutex::new(defs))
    }

    /// A clone of the current stash, for a reader that must not hold the lock across its
    /// work — [`reconcile`] takes one at its top and computes from it.
    pub(crate) fn snapshot(&self) -> HashMap<String, EffectiveDef> {
        self.lock().clone()
    }

    /// Install a freshly reconciled stash, replacing the contents wholesale.
    ///
    /// A [`release`](Self::release) landing *during* the reconcile that produced `next` is
    /// overwritten (the reconcile's captured `running` set still held the name), so one
    /// stash entry can outlive its stop edge. Bounded and unobservable: the client's card
    /// is already gone and nothing re-adds it, and the entry is pruned at the very next
    /// reload, by then out of `running`.
    pub(crate) fn install(&self, next: HashMap<String, EffectiveDef>) {
        *self.lock() = next;
    }

    /// Release `name`'s stash entry, reporting whether it was there — i.e. whether `name`
    /// was a live orphan.
    pub(crate) fn release(&self, name: &str) -> bool {
        self.lock().remove(name).is_some()
    }

    /// Poison-tolerant lock: a panic in one holder must not wedge the reload path.
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, EffectiveDef>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// A service's **effective definition** (ADR-0028): the cloned service block plus the
/// cloned definitions of every shared resource it reaches — the referenced agents,
/// sandboxes, and reachable workflows. Two effective defs compare structurally (every
/// config type is `Clone + Eq`), so a reload that edits a service **or any shared
/// definition it depends on** is detectable as drift, marking a running service stale.
///
/// Usually computed twice from two configs and compared on the spot. It is also the value
/// [`ConfigOfRecord::orphan_defs`] stashes when a service leaves the config while its
/// instance keeps running, so that the same comparison can be made against a definition
/// that has since been deleted — a re-adopt is a comparison, not a presumption.
///
/// Every part is stored **span-stripped** ([`StripSpans`]), so `PartialEq` *is*
/// semantic identity and no caller can forget: drift means "this service now behaves
/// differently", never "the bytes that produced it moved down a line". A comment added
/// above a service must not cost a restart.
///
/// Not every field bears on a *running* instance, though: `autostart` is
/// initial-state-only, so `stale` compares the [`EffectiveDef::autostart_blind`]
/// projection while `changed` compares the whole def (ADR-0028 amendment).
///
/// An opaque setting compares by **value** wherever its provider declared the key's type:
/// [`reconcile`] canonicalizes both configs through a [`SettingsSchema`] before computing
/// any def, so a trigger's `every "60s"` and `every "1m"` are the same trigger. A key no
/// provider declared keeps its spelling as its identity — a Trello list named `1m` is not
/// the list named `60s` — and so does the call-site `worker { … }` override tree, whose
/// bytes `variant_name` hashes (ADR-0028 amendment).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectiveDef {
    service: Service,
    /// The reachable workflow definitions, sorted by name (a `run_workflow` target,
    /// transitively), so an edit to a shared workflow drifts every caller.
    workflows: Vec<Workflow>,
    /// The referenced agent definitions, sorted by name, so an edit to a shared agent
    /// drifts every referencing service.
    agents: Vec<Agent>,
    /// The referenced sandbox definitions, sorted by name, so an edit to a shared
    /// sandbox policy drifts every referencing service.
    sandboxes: Vec<Sandbox>,
}

impl EffectiveDef {
    /// This definition with `autostart` erased: the view a **running instance** has of
    /// its own config. `autostart` decides whether a service is armed at boot and is
    /// never read again, so two defs differing in nothing else describe the same running
    /// behaviour — restarting on that drift would accomplish nothing (ADR-0028).
    ///
    /// A projection (clone-and-erase), not a field-wise comparison: `blind(a) != blind(b)`
    /// implies `a != b`, so `stale ⊆ changed` holds by construction, and a field added to
    /// [`Service`] later keeps being compared by default — the direction that fails safe.
    fn autostart_blind(&self) -> Self {
        let mut blind = self.clone();
        blind.service.autostart = false;
        blind
    }
}

/// The distinct shared-resource names a service reaches: workflow targets, agent
/// names, and sandbox names, gathered across its reachable bodies.
#[derive(Default)]
struct ReachableRefs {
    workflows: Vec<String>,
    agents: Vec<String>,
    sandboxes: Vec<String>,
}

/// Compute a service's [`EffectiveDef`] (ADR-0028): walk its `init`/`on_trigger`/
/// `cleanup` (descending into nested bodies and `run_workflow` targets once) for the
/// shared resources it references, then snapshot those definitions resolved against
/// `config`, span-stripped. Pure — no I/O, no host read.
fn effective_def(config: &Config, service: &Service) -> EffectiveDef {
    let mut refs = ReachableRefs::default();
    let mut seen_workflows: Vec<&str> = Vec::new();
    // The whole-service `sandbox NAME` property is sugar over an outermost
    // `in_sandbox NAME` around every body (ADR-0015 §2), desugared later in the app
    // layer — so it leaves no `Step::InSandbox` for the walk below to find. A service
    // confined *only* via the property still depends on that policy: an edit to it
    // changes the service's confinement at the next restart, so it must drift. Fold
    // the name in as if a top-level `in_sandbox` referenced it, as `confinable_stacks`
    // does for the doctor probe.
    if let Some(name) = &service.sandbox {
        push_unique(&mut refs.sandboxes, name);
    }
    for body in [&service.init, &service.on_trigger, &service.cleanup] {
        collect_reachable_refs(body, config, &mut refs, &mut seen_workflows);
    }
    EffectiveDef {
        service: service.clone().stripped(),
        workflows: resolve_sorted(&refs.workflows, &config.workflows, |w| &w.name).stripped(),
        agents: resolve_sorted(&refs.agents, &config.agents, |a| &a.name).stripped(),
        sandboxes: resolve_sorted(&refs.sandboxes, &config.sandboxes, |s| &s.name).stripped(),
    }
}

/// Resolve `names` to their definitions in `defs` (dropping any that no longer exist)
/// and sort by name, so the comparison is order-independent and structural.
fn resolve_sorted<T: Clone>(names: &[String], defs: &[T], name_of: impl Fn(&T) -> &str) -> Vec<T> {
    let mut out: Vec<T> = names
        .iter()
        .filter_map(|n| defs.iter().find(|d| name_of(d) == n.as_str()).cloned())
        .collect();
    out.sort_by(|a, b| name_of(a).cmp(name_of(b)));
    out
}

/// Walk `steps` (and nested bodies, plus `run_workflow` targets once) appending the
/// distinct shared-resource names referenced. Mirrors the existing reachability walks
/// ([`collect_in_sandbox_names`]/[`collect_retuning`]); `seen_workflows` breaks a
/// `run_workflow` reference cycle so the walk terminates.
///
/// The `match` below is **deliberately exhaustive**: no `_ =>` arm, no `..` in a
/// pattern. Reload staleness must have no false negatives, so a new ref-bearing or
/// body-bearing [`Step`] variant has to be classified here or the crate does not
/// build. Under-reporting a reference means a service silently keeps running against
/// an edited definition; that must not be reachable by forgetting to update a walker.
fn collect_reachable_refs<'a>(
    steps: &'a [Step],
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    for step in steps {
        match step {
            Step::RunAgent { name, over: _ } => push_unique(&mut refs.agents, name),
            Step::InSandbox { name, body } => {
                push_unique(&mut refs.sandboxes, name);
                collect_reachable_refs(body, config, refs, seen_workflows);
            }
            // `if` has two bodies, and the guard is an expression over command steps:
            // a ref in an `else` branch — or, one day, in a guard leaf — is reachable.
            Step::If {
                guard,
                body,
                else_body,
            } => {
                collect_guard_refs(guard, config, refs, seen_workflows);
                collect_reachable_refs(body, config, refs, seen_workflows);
                collect_reachable_refs(else_body, config, refs, seen_workflows);
            }
            Step::Repeat { times: _, body }
            | Step::InWorktree { rev: _, body }
            | Step::InEnv { bindings: _, body }
            | Step::InParallel { body }
            // Dead post-expansion (the loop pass leaves no `foreach` in a lowered
            // `Config`), but recurse the body so the exhaustive walk keeps reporting
            // every reachable ref even if that invariant ever regresses.
            | Step::ForEach {
                vars: _,
                map: _,
                body,
                line: _,
            } => {
                collect_reachable_refs(body, config, refs, seen_workflows);
            }
            Step::RunWorkflow { name } => {
                if !seen_workflows.contains(&name.as_str()) {
                    push_unique(&mut refs.workflows, name);
                    seen_workflows.push(name);
                    if let Some(wf) = config.workflows.iter().find(|w| &w.name == name) {
                        collect_reachable_refs(&wf.steps, config, refs, seen_workflows);
                    }
                }
            }
            // Leaves that name no shared resource. Listed one by one, and destructured
            // in full, so a new field on any of them is a compile error too.
            Step::RunCmd {
                cmd: _,
                timeout: _,
                detached: _,
            }
            | Step::PathExists { path: _ }
            | Step::IsFile { path: _ }
            | Step::IsDir { path: _ }
            | Step::DeleteFile { path: _, props: _ }
            | Step::DeleteDir { path: _, props: _ }
            | Step::CreateDir { path: _, props: _ }
            | Step::Break { line: _ }
            | Step::AfkdQuit { line: _ }
            | Step::AfkdReload { line: _ }
            | Step::AfkdLifecycle {
                action: _,
                target: _,
                wait: _,
                timeout: _,
                line: _,
            }
            | Step::Sleep { dur: _ }
            | Step::Fail {
                reason: _,
                line: _,
                file: _,
            } => {}
        }
    }
}

/// Walk a [`Step::If`]'s guard expression for the shared resources its command-step
/// leaves reference, descending through `not`/`&&`/`||` (ADR-0053 §2).
///
/// Today a guard leaf can never name one: `COMMAND_KEYWORDS` forbids `run_agent`,
/// `run_workflow` and `in_sandbox` inside a guard, so this contributes nothing. It
/// exists so that widening that grammar cannot silently reintroduce a stale-marker
/// false negative.
fn collect_guard_refs<'a>(
    guard: &'a Guard,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    match guard {
        Guard::Cmd(step) => {
            collect_reachable_refs(std::slice::from_ref(step), config, refs, seen_workflows)
        }
        Guard::Not(inner) => collect_guard_refs(inner, config, refs, seen_workflows),
        Guard::And(lhs, rhs) | Guard::Or(lhs, rhs) => {
            collect_guard_refs(lhs, config, refs, seen_workflows);
            collect_guard_refs(rhs, config, refs, seen_workflows);
        }
    }
}

/// Push `name` onto `out` if it is not already present (the small de-dup the
/// reachability walks share).
fn push_unique(out: &mut Vec<String>, name: &str) {
    if !out.iter().any(|n| n == name) {
        out.push(name.to_string());
    }
}

/// The pure result of reconciling a reloaded config against the running set
/// (ADR-0028), each a list of service names:
/// - `added` — a new id (not in the old config, not running): inserted as Stopped.
/// - `replaced` — an id present in both: its recipe is replaced.
/// - `orphaned` — a removed id that is **running**: kept running, flagged orphan.
/// - `dropped` — a removed id that is **not** running: its card is dropped from the
///   dashboard, counted toward `removed`. `orphaned` and `dropped` are the
///   mutually-exclusive split of "removed" — the running half vs. the not-running half.
/// - `adopted` — a returning id (back in the config) that is still running as an
///   orphan: re-bound to its running instance, no duplicate. Its returning definition is
///   compared against the [`ConfigOfRecord::orphan_defs`] stash, so it lands in
///   `changed`/`stale` only when it really drifted while it was away.
/// - `stale` — the subset of `replaced ∪ adopted` that is currently **running** and whose
///   running instance *would behave differently*: its [`EffectiveDef`] drifted in a field
///   the live instance can observe, i.e. its [`EffectiveDef::autostart_blind`] projection
///   drifted. Drives the 🕸️ stale marker; the cure is a restart.
/// - `changed` — the subset of `replaced ∪ adopted` whose *definition differs*: the full
///   [`EffectiveDef`] drifted, **regardless of run state** (`stale ⊆ changed`). Drives the
///   reload summary's changed count, never a marker (a stopped drift counts but earns no
///   🕸️, and so does an `autostart` flip on a running service).
/// - `orphan_defs` — the stash the caller must carry into the **next** config-of-record.
pub(crate) struct Reconcile {
    pub added: Vec<String>,
    /// Ids present in both configs. Part of the reconcile contract (and asserted by the
    /// reconcile tests), but the reload wiring needs no per-id action for them: the
    /// config-of-record (and its recipe map) is swapped wholesale, and the user-visible
    /// signal for a replaced-and-drifted running service is `stale`. Hence no non-test
    /// reader — annotated rather than dropped, to keep the contract complete.
    // Allowed because the readers are all tests (`reconcile_matrix.rs` and the in-crate
    // reload tests assert on it), which rustc's `dead_code` lint does not count.
    #[allow(dead_code)]
    pub replaced: Vec<String>,
    pub orphaned: Vec<String>,
    /// A removed id that is **not** running: its stale card is dropped from the
    /// dashboard synchronously on the reload-apply path and counted toward `removed`.
    pub dropped: Vec<String>,
    /// A returning orphan re-adopted this reload. Read by the headless reload-apply path:
    /// broadcast to the client in the rich reload result (so the re-adopted card comes back
    /// on the dashboard) and counted into the `reload_summary` line the daemon logs and
    /// `afkd top` flashes.
    pub adopted: Vec<String>,
    pub stale: Vec<String>,
    /// Every id whose effective definition drifted (the `stale` running subset plus the
    /// stopped/adopted ones). Drives the reload summary's `changed` count: a metadata edit
    /// on a stopped service — or a `group`/`icon` regroup on a running one — is a `changed`
    /// drift that earns no 🕸️ marker (that is `stale`), but the summary must still name it,
    /// so the count reads the full set here, not the running subset.
    pub changed: Vec<String>,
    /// The orphan-def stash for the config-of-record this reload is about to install:
    /// the surviving entries of `old.orphan_defs` plus the freshly `orphaned` ids, each
    /// snapshotted against the **old** config (the only one that still defines them).
    /// Returned rather than written through `old`, so `reconcile` stays pure and the whole
    /// stash lifecycle is testable without the reload wiring.
    pub orphan_defs: HashMap<String, EffectiveDef>,
}

/// What a config **means**: span-stripped, with every provider-declared duration key
/// canonicalized to its value (ADR-0028 amendment). The one definition the reload compares
/// against, so the two comparisons below — `behaves_the_same` and every [`EffectiveDef`] —
/// cannot answer differently.
///
/// A projection, in the family of [`StripSpans`] and [`EffectiveDef::autostart_blind`]:
/// lossy, one-way, only ever compared. The canonical clone never reaches the dashboard (the
/// info view renders the trigger's raw settings) and never reaches a provider.
fn canonical(config: &Config, schema: &dyn SettingsSchema) -> Config {
    let mut out = config.clone().stripped();
    afkd_config::canonicalize_durations(&mut out, schema);
    out
}

/// Whether the reloaded config `a` **behaves** the same as `b`: [`semantically_eq`] widened
/// with the schema's declared-duration canonicalization. The reload's "Config unchanged"
/// notion — the fast path a formatting-only rewrite (a comment, a reflow, `every 1m` written
/// `every 60s`) must hit.
pub(crate) fn behaves_the_same(a: &Config, b: &Config, schema: &dyn SettingsSchema) -> bool {
    canonical(a, schema) == canonical(b, schema)
}

/// Reconcile a reloaded `new` config against the last-good config-of-record `old` and
/// the set of currently `running` service names (ADR-0028). Pure — distinguishes the
/// four ADR cases by membership (in-old / in-new / running) and computes `stale` by
/// autostart-blind [`EffectiveDef`] drift on the running subset. Also returns the
/// orphan-def stash the caller carries into the next config-of-record.
///
/// Every comparison is made over the [`canonical`] form of both configs, so a duration
/// respelled in a key its provider declared drifts nothing. `schema` is `&'static` data, not
/// the [`ProviderRegistry`] — which is what keeps this function pure, and what lets a test
/// inject a schema that declares nothing and observe the byte-compare underneath.
pub(crate) fn reconcile(
    old: &ConfigOfRecord,
    new: &Config,
    running: &HashSet<String>,
    schema: &dyn SettingsSchema,
) -> Reconcile {
    // Both sides, reduced to what they mean. Every `effective_def` below reads these, so the
    // orphan-def stash is canonical too and a re-adopt compares like for like. Two whole-
    // `Config` clones per human keypress.
    let old_config = canonical(&old.config, schema);
    let new = &canonical(new, schema);
    // The shared stash, read once: `reconcile` stays a pure function of its inputs, and a
    // concurrent stop-edge `release` cannot change the verdicts mid-computation.
    let stashed = old.orphan_defs.snapshot();

    let old_names: HashSet<&str> = old_config
        .services
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    let new_names: HashSet<&str> = new.services.iter().map(|s| s.name.as_str()).collect();

    let mut added = Vec::new();
    let mut replaced = Vec::new();
    let mut adopted = Vec::new();
    for svc in &new.services {
        let name = &svc.name;
        if old_names.contains(name.as_str()) {
            // Present in both → its recipe is replaced.
            replaced.push(name.clone());
        } else if running.contains(name) {
            // A returning id whose running orphan is still live → re-bind (adopt).
            adopted.push(name.clone());
        } else {
            // Brand-new id → inserted as Stopped.
            added.push(name.clone());
        }
    }

    // A removed id splits on whether it is still running: running → orphaned (kept
    // running, flagged); not running → dropped (its stale card is removed on apply).
    let mut orphaned = Vec::new();
    let mut dropped = Vec::new();
    for svc in &old_config.services {
        let name = &svc.name;
        if !new_names.contains(name.as_str()) {
            if running.contains(name) {
                orphaned.push(name.clone());
            } else {
                dropped.push(name.clone());
            }
        }
    }

    // Changed vs stale, the two different questions: `changed` is every `replaced` id whose
    // effective def differs, regardless of run state (drives the summary's count); `stale`
    // is the running subset of that whose *running instance* would behave differently — so
    // it compares the autostart-blind projection, carving out the one initial-state-only
    // field (drives the 🕸️ marker). `effective_def` is evaluated once per replaced id; the
    // blind clones are paid only on the changed-and-running path.
    let mut changed = Vec::new();
    let mut stale = Vec::new();
    for name in &replaced {
        let old_svc = old_config.services.iter().find(|s| &s.name == name);
        let new_svc = new.services.iter().find(|s| &s.name == name);
        if let (Some(o), Some(n)) = (old_svc, new_svc) {
            let (old_def, new_def) = (effective_def(&old_config, o), effective_def(new, n));
            if old_def != new_def {
                changed.push(name.clone());
                if running.contains(name) && old_def.autostart_blind() != new_def.autostart_blind()
                {
                    stale.push(name.clone()); // stale is running-only, and autostart-blind.
                }
            }
        }
    }
    // An adopted id re-binds a running orphan, whose definition the cor stashed when it left
    // (`stashed`, read here *before* it is pruned below). So the same two questions get
    // the same two answers as on the replaced path — an orphan pasted back verbatim drifted
    // nothing — and the running-only gate is free, since an adopted id runs by construction.
    // A missing stash entry means the orphan's baseline was never recorded (unreachable via
    // the reload wiring, which always reconciles the reload that orphaned it): fail safe by
    // presuming the running instance predates the readded definition.
    for name in &adopted {
        let Some(n) = new.services.iter().find(|s| &s.name == name) else {
            continue;
        };
        let new_def = effective_def(new, n);
        match stashed.get(name) {
            Some(old_def) if *old_def == new_def => {} // Re-added verbatim: neither.
            Some(old_def) => {
                changed.push(name.clone());
                if old_def.autostart_blind() != new_def.autostart_blind() {
                    stale.push(name.clone());
                }
            }
            None => {
                changed.push(name.clone());
                stale.push(name.clone());
            }
        }
    }

    // The stash for the next config-of-record. The filter is the whole pruning story: an
    // adopted or re-added id is in `new_names` and leaves; an orphan whose instance died
    // (however it died — a crash emits no stop edge) is out of `running` and leaves; a
    // persistent orphan, in neither config and still running, is invisible to every bucket
    // above and stays. Newly-orphaned defs are snapshotted against `old_config`, i.e.
    // *before* the caller swaps the config that defines them.
    let mut orphan_defs: HashMap<String, EffectiveDef> = stashed
        .iter()
        .filter(|(name, _)| !new_names.contains(name.as_str()) && running.contains(*name))
        .map(|(name, def)| (name.clone(), def.clone()))
        .collect();
    for name in &orphaned {
        if let Some(svc) = old_config.services.iter().find(|s| &s.name == name) {
            orphan_defs.insert(name.clone(), effective_def(&old_config, svc));
        }
    }

    Reconcile {
        added,
        replaced,
        orphaned,
        dropped,
        adopted,
        stale,
        changed,
        orphan_defs,
    }
}

/// Map an engine [`Shutdown`] to the binary's [`Outcome`]. Kept separate so the
/// exit-intent policy is unit-testable without spawning processes or signals.
///
/// A `Graceful` drain maps to `Success`, a `Forced` one to `Interrupted`. The
/// `afkd_quit` step drains the daemon and exits through this same `Graceful →
/// Success` path (exit 0); the process manager owns relaunch.
pub(crate) fn outcome_of(shutdown: Shutdown) -> Outcome {
    match shutdown {
        Shutdown::Graceful => Outcome::Success,
        Shutdown::Forced => Outcome::Interrupted,
    }
}

// --- The provider registry: the one vendor-aware composition point ----------

/// The agent shells the providers validate and the interpreter runs against:
/// every defined agent **plus** one **effective agent variant** per distinct
/// retuning call-site override (ADR-0007 §5.1), each with its `worker_kind`
/// defaulted.
///
/// An override is "sugar for an anonymous, pre-validated agent variant"
/// (ADR-0007 §5.1): so that a typo'd or unsupported override key is a load-time
/// configuration error — through the *same* provider validation as a named
/// agent — every `(agent, override)` combination written in the config is
/// resolved here to its effective variant ([`Agent::effective_variant`]) and
/// added to the list the worker router validates. The interpreter selects the
/// matching variant at run time by recomputing its name
/// ([`afkd_config::variant_name`]), so the worker task stays settings-free
/// (ADR-0006 §5).
///
/// An empty `worker_kind` becomes [`DEFAULT_WORKER_KIND`] here (on both the base
/// agents and the variants, which inherit the base kind), so the router routes
/// by a concrete kind and the core stores no vendor default.
fn resolved_agents(config: &Config) -> Vec<Agent> {
    let by_name: HashMap<&str, &Agent> =
        config.agents.iter().map(|a| (a.name.as_str(), a)).collect();

    // Start with every defined agent.
    let mut agents: Vec<Agent> = config.agents.clone();

    // Add one variant per distinct retuning call-site override, de-duplicated by
    // the variant's (content-derived) name so each is validated/registered once.
    let mut seen: std::collections::HashSet<String> =
        agents.iter().map(|a| a.name.clone()).collect();
    for (name, over) in retuning_calls(config) {
        let Some(base) = by_name.get(name.as_str()) else {
            // An unknown agent name is the interpreter's fault to report at run
            // time (as today); nothing to register here.
            continue;
        };
        let variant = base.effective_variant(&over);
        if seen.insert(variant.name.clone()) {
            agents.push(variant);
        }
    }

    for agent in &mut agents {
        if agent.worker_kind.is_empty() {
            agent.worker_kind = DEFAULT_WORKER_KIND.to_string();
        }
    }
    agents
}

/// Collect every **retuning** `run_agent` call in the config — its agent name and
/// override — across **all three** of each service's bodies (`init`/`on_trigger`/
/// `cleanup`, the same set every other reachability walk covers) and all workflows,
/// descending into nested `repeat`/`if`/`in_worktree`/`in_sandbox`/`in_env`/`in_parallel`
/// bodies. A call the walk misses is never registered as a variant, and the worker then
/// resolves its unknown name to the **default** configuration at run time — silently
/// dropping the override instead of faulting — so an under-reporting walk here is a
/// wrong-behaviour bug, not a diagnostic one.
///
/// Prompt-only calls are skipped: they do not vary the agent (they reuse its base
/// variant), so they need no separate registration ([`AgentOverride::retunes`]).
fn retuning_calls(config: &Config) -> Vec<(String, AgentOverride)> {
    let mut calls = Vec::new();
    for service in &config.services {
        for body in [&service.init, &service.on_trigger, &service.cleanup] {
            collect_retuning(body, &mut calls);
        }
    }
    for workflow in &config.workflows {
        collect_retuning(&workflow.steps, &mut calls);
    }
    calls
}

/// Walk `steps` (and their nested bodies) appending every retuning `run_agent`
/// call to `out`.
fn collect_retuning(steps: &[Step], out: &mut Vec<(String, AgentOverride)>) {
    for step in steps {
        match step {
            Step::RunAgent { name, over } if over.retunes() => {
                out.push((name.clone(), over.clone()));
            }
            // A retuning call inside an `else` branch retunes just the same.
            Step::If {
                body, else_body, ..
            } => {
                collect_retuning(body, out);
                collect_retuning(else_body, out);
            }
            Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InSandbox { body, .. }
            | Step::InEnv { body, .. }
            | Step::InParallel { body } => {
                collect_retuning(body, out);
            }
            _ => {}
        }
    }
}

/// Whether the compiled-in embed carries a skill named `name` — the app-side
/// membership predicate for the **static** pass (the app owns `include_dir!`, so it
/// is the one layer that can answer this at all).
///
/// Hermetic by construction: the embed is a compiled-in static, so this touches no
/// filesystem — which is what lets `validate`, whose whole contract is
/// config-only, ask it. It is the same question
/// [`SkillPrep::is_bundled`](afkd_engine::skills::SkillPrep::is_bundled) answers on
/// the resolution path, over the same [`bootstrap::embedded_skills`] provider.
fn is_bundled_skill(name: &str) -> bool {
    bootstrap::embedded_skills().contains(name)
}

/// Every declared `skills` name the compiled-in embed does **not** carry, as
/// [`ConfigWarning::UnbundledSkill`] notes with an unstamped `file` (ADR-0017 §5).
///
/// A name that resolves nowhere is silently dropped at run time — nothing is staged,
/// and the agent improvises without the helper it was configured with — so the static
/// pass says what it can before the run. It **warns** rather than faults because it
/// can only prove a name IS bundled: a physical skills root on the target host may
/// legitimately supply an unbundled one, and rejecting that config would be wrong
/// (`doctor`, which may stat, is the surface that decides). See
/// [`ConfigWarning::UnbundledSkill`].
///
/// **Pure — and the signature is the guarantee.** It takes no [`FileSystem`] and no
/// root, so it *cannot* stat: `validate` stays config-only however this evolves.
///
/// Two sources, because either can carry the typo:
/// - each `agent` definition's own `skills`, located at the agent's header line;
/// - each call-site `run_agent … { worker { skills … } }` override
///   ([`AgentOverride::skills`]), over the same reachability set
///   [`retuning_calls`] walks (all three service bodies and every workflow,
///   descending nested bodies). No [`Step`] carries a source line, so a call-site
///   note is located at the enclosing `service`/`workflow` header and its wording
///   says it came from an override.
fn collect_unbundled_skill_warnings(config: &Config) -> Vec<ConfigWarning> {
    let mut warnings: Vec<ConfigWarning> = Vec::new();
    let mut push = |agent: &str, skill: &str, origin: SkillOrigin, line: usize| {
        if is_bundled_skill(skill) {
            return;
        }
        let warning = ConfigWarning::UnbundledSkill {
            agent: agent.to_string(),
            skill: skill.to_string(),
            origin,
            line,
            file: PathBuf::new(),
        };
        // The same name written twice (two call sites in one service, a definition
        // repeated) is one note: dedupe by the whole warning, so nothing that differs
        // in agent, origin, or line is collapsed.
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    };
    for agent in &config.agents {
        for skill in &agent.skills {
            push(&agent.name, skill, SkillOrigin::Definition, agent.line);
        }
    }
    for service in &config.services {
        for body in [&service.init, &service.on_trigger, &service.cleanup] {
            for (agent, skill) in call_site_skills(body) {
                push(&agent, &skill, SkillOrigin::CallSite, service.line);
            }
        }
    }
    for workflow in &config.workflows {
        for (agent, skill) in call_site_skills(&workflow.steps) {
            push(&agent, &skill, SkillOrigin::CallSite, workflow.line);
        }
    }
    warnings
}

/// Every `(agent, skill)` pair a `run_agent` call-site `worker { skills … }` override
/// names in `steps`, descending the nested `repeat`/`if`/`in_worktree`/`in_sandbox`/
/// `in_env`/`in_parallel` bodies — the same reachability set [`collect_retuning`]
/// walks, as a sibling walk rather than a widening of it: `retuning_calls` drops both
/// the enclosing construct and the non-retuning calls, and widening it would perturb
/// [`resolved_agents`].
fn call_site_skills(steps: &[Step]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    collect_call_site_skills(steps, &mut out);
    out
}

/// Walk `steps` (and their nested bodies) appending each call-site `skills` override's
/// `(agent, skill)` pairs to `out`.
fn collect_call_site_skills(steps: &[Step], out: &mut Vec<(String, String)>) {
    for step in steps {
        match step {
            Step::RunAgent { name, over } => {
                for skill in over.skills.iter().flatten() {
                    out.push((name.clone(), skill.clone()));
                }
            }
            // An override inside an `else` branch is written just the same.
            Step::If {
                body, else_body, ..
            } => {
                collect_call_site_skills(body, out);
                collect_call_site_skills(else_body, out);
            }
            Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InSandbox { body, .. }
            | Step::InEnv { body, .. }
            | Step::InParallel { body } => {
                collect_call_site_skills(body, out);
            }
            _ => {}
        }
    }
}

/// Assemble one [`SupervisedService`] per service in `config`, validating every
/// agent and trigger through its provider.
///
/// Each service's trigger is looked up by its generic `kind` and built from its
/// settings (an unknown kind ⇒ [`ConfigError::UnknownKind`]); its
/// [`ServiceRunner`] injects the shared worker router and the system adapters,
/// using the scratch policy the trigger provider declares.
fn build_services(
    config: &Config,
    process_groups: &Arc<ChildProcessGroups>,
    active_runs: &Arc<ActiveRuns>,
    sink_for: Option<SinkFor>,
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
    format: LogFormat,
) -> Result<Vec<SupervisedService>, ConfigError> {
    let providers = ProviderRegistry::builtin();
    let agents = resolved_agents(config);
    // The router is shared by every service; its providers' host requirements are
    // therefore config-wide and stamped onto each built service node (ADR-0014 §7).
    // The worker warnings it also computes (an unrecognized `model`) are **dropped**
    // here on purpose: they are surfaced from the up-front `validate_report`, and this
    // construct path has no root config path to stamp them with — re-surfacing them
    // would double-emit on run/doctor. The library `validate()`/`doctor()` therefore do
    // not carry the worker warning; the CLI surfaces are the contract.
    let (router, worker_requirements, _worker_warnings) =
        build_worker_router(&providers, &agents, process_groups)?;

    // Load-time well-formedness of every defined sandbox policy (ADR-0011 §6),
    // HERMETICALLY (ADR-0010): `afkd_sandbox::validate` checks each policy's
    // intent keys offline — no spawn, no probe — so a malformed policy (unknown key
    // incl. the removed `enforcement`, bad `network`, non-string path) fails HERE
    // with a source line, not at first spawn. ADR-0015: a policy is no longer
    // attached per-service, so every *defined* sandbox is validated up front
    // (whether or not an `in_sandbox` step uses it), as one stack of attachments.
    // The name→policy registry, built ONCE here and reused for the whole-config
    // validate stack below *and* threaded into every `build_service` — so the
    // per-service walk resolves `in_sandbox` names against this shared registry
    // instead of rebuilding it per service (O(services × sandboxes) → built once).
    let registry = sandbox_registry(&config.sandboxes);
    let all_stack = SandboxStack(registry.iter().map(|(_, p)| p.clone()).collect());
    afkd_sandbox::validate(&all_stack).map_err(|err| ConfigError::InvalidSetting {
        kind: "sandbox".to_string(),
        key: "sandbox".to_string(),
        line: err.line(),
        problem: err.message().to_string(),
    })?;

    // The width the `[service-name]` console labels align to: the longest service
    // name across the whole config, computed once here so every per-service prefix
    // pads its closing bracket to the same column (message text starts in a fixed
    // column regardless of name length). A plain `usize` carried as data — no global
    // state in the engine.
    let name_width = config
        .services
        .iter()
        .map(|s| s.name.len())
        .max()
        .unwrap_or(0);

    // The real filesystem the per-service build reads skill manifests through
    // (ADR-0044): constructed once and shared, mirroring how the engine's resolution
    // takes a `&dyn FileSystem`. Read-only at build time — no staging, no mutation —
    // so the ADR-0010 hermeticity contract holds.
    let fs = afkd_system::RealFileSystem::new();
    let shared = ConfigWiring {
        providers: &providers,
        config,
        agents: &agents,
        router: &router,
        worker_requirements: &worker_requirements,
        registry: &registry,
        process_groups,
        active_runs,
        fs: &fs,
        name_width,
        sink_for,
        reporter,
        format,
        // The one place the real system log clock is named (beside the trigger
        // providers' `SystemWallClock`): resolved once here, shared by every
        // service's stamping sink.
        stamp_clock: Arc::new(SystemLogClock::new()),
    };
    let mut services = Vec::with_capacity(config.services.len());
    for service in &config.services {
        services.push(build_service(&shared, service)?);
    }
    Ok(services)
}

/// The config-wide wiring `build_services` assembles **once** and every
/// per-service [`build_service`] call reads identically: the provider registry,
/// the whole config, the resolved agents, the shared worker router and its
/// config-wide host requirements, the prebuilt name→policy sandbox registry, and
/// the shared process-groups chokepoint. Grouped so the per-service builder takes
/// the shared context plus the one `service` it is building, rather than threading
/// each shared input as a separate argument.
struct ConfigWiring<'a> {
    providers: &'a ProviderRegistry,
    config: &'a Config,
    agents: &'a [Agent],
    router: &'a Arc<dyn Worker + Send + Sync>,
    worker_requirements: &'a [HostRequirement],
    registry: &'a [(String, SandboxPolicy)],
    process_groups: &'a Arc<ChildProcessGroups>,
    /// The shared service → active-run-token registry every built [`ServiceRunner`]
    /// registers its fires into (ADR-0026), so the supervisor's Force arm can resolve
    /// and SIGKILL a wedged service's in-flight child group. The **same** `Arc` the
    /// Supervisor reads (minted by `build_first`); a throwaway on the hermetic
    /// `validate`/`doctor` build, where no fire runs so registration is inert.
    active_runs: &'a Arc<ActiveRuns>,
    /// The real filesystem seam the per-service build reads skill manifests through
    /// (ADR-0044): each service resolves its agents' skills and folds their declared
    /// executables into its host requirements at build time, **read-only** (no
    /// staging, no mutation), so `doctor` sees them. Borrowed for the whole build,
    /// the same way the engine's resolution takes a `&dyn FileSystem`.
    fs: &'a dyn afkd_engine::filesystem::FileSystem,
    /// The column the per-service `[name]` console labels align to: the longest
    /// service name across the config, so each built service's [`LinePrefix`] pads
    /// to a common width.
    name_width: usize,
    /// The optional per-service log-sink factory (ADR-0027): `Some(f)` would mint a
    /// sink per service name, but no caller passes one (see [`SinkFor`]); every build —
    /// the supervised headless run and the hermetic `validate`/`doctor` construct-and-drop
    /// alike — passes `None` and so leaves every service on the default console
    /// [`StdioSink`](afkd_engine::log::StdioSink), wrapped in the `yymmdd hh:mm:ss.sss`
    /// stamping decorator so the service's console stream is timestamp-prefixed (the
    /// inner `StdioSink` bytes are unchanged; the emitted line is not). A supplied
    /// factory's sink would instead be taken **unwrapped** — a capturing surface stamps
    /// from its own structured time rather than a baked date string (ADR-0042). Borrowed
    /// for the duration of the build.
    sink_for: Option<SinkFor<'a>>,
    /// Binds the **same** `Arc<dyn Reporter>` the supervisor binds, so events land on the
    /// right card with no double-counting.
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
    /// The headless log format (ADR-0059): `Console` (the default `[name]`-prefixed
    /// stamped stream) or `Json` (one object per line). Consulted only on the
    /// `None`-`sink_for` build, i.e. every build there is (see [`SinkFor`]); on the
    /// hermetic `validate`/`doctor` one nothing is ever emitted, so the choice is inert.
    format: LogFormat,
    /// The civil-time clock every service's log sink is stamped against (the
    /// `yymmdd hh:mm:ss.sss` log-timestamp feature). Built once at the composition
    /// root over the real [`SystemLogClock`] (system zone resolved once) and shared
    /// across services, so each per-service sink wraps the same cheap clock.
    stamp_clock: Arc<dyn afkd_engine::logclock::LogClock>,
}

/// The per-surface line prefix (ADR-0042/0059): a surface that carries the service name
/// out-of-band renders a truly empty prefix (the `[service]` segment is dropped — today
/// the **JSON** stream, which carries it as a field, and a capturing [`SinkFor`] would
/// too if any caller passed one), while the plain **console** path (and the hermetic
/// `validate`/`doctor` build) keeps the aligned `[service]` label padded to the
/// config-wide `width`. A small pure seam so the per-surface choice is
/// unit-testable without exercising the whole `build_service`.
fn service_prefix(drop_service_label: bool, name: &str, width: usize) -> LinePrefix {
    if drop_service_label {
        LinePrefix::empty()
    } else {
        LinePrefix::aligned(name, width)
    }
}

/// Where a fire's **verbatim** child output goes — the `run_agent` decoded stream and
/// the `run_cmd` stdout/stderr drains (ADR-0059 firehose split). `to_stdout` ⇒ the tee
/// itself (stdout + `run.log`): a by-hand foreground run whose stdout is a terminal,
/// which must still print child output to that terminal. Otherwise ⇒ the tee's
/// file-only branch ([`RunFileTee::file_sink`], `run.log` only): a daemon, whose stdout
/// is a journald pipe, keeps the agent firehose out of the journal while afkd's own
/// records keep riding the tee to it. Either way `run.log` stays byte-for-byte complete
/// — both handles write the same `RunFile`. Pure, so the tty gate's two outcomes are
/// unit-testable; only the one `is_terminal()` call at the wiring site is process-global
/// (the treatment `run_headless` and `cli/render.rs` already give such tty facts).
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

/// Build one supervised service: look up + construct its trigger provider, then
/// wrap it in a [`ServiceRunner`] over the shared router.
fn build_service(
    shared: &ConfigWiring,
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
        fs,
        name_width,
        sink_for,
        reporter,
        format,
        stamp_clock,
    } = shared;
    let kind = service.trigger.kind.clone();
    let factory = providers
        .trigger(&kind)
        .ok_or_else(|| ConfigError::UnknownKind {
            role: "trigger".to_string(),
            suggestion: afkd_config::nearest_keyword(&kind, &providers.trigger_kinds()),
            kind: kind.clone(),
            line: service.trigger.line,
        })?;
    // The service's log sink (ADR-0027), minted ONCE here so the same `Arc` reaches
    // every consumer: the trigger (its drive-path diagnostics, e.g. a failed watch
    // arm), the command runner, and the supervisor's init/cleanup fault path. The
    // `sink_for` would build a capturing sink, but no caller passes one (see `SinkFor`),
    // so every build takes the `None` arm: the default console `StdioSink`. Minting one
    // sink — not one per consumer — keeps a service's whole output (child stdout/stderr,
    // trigger faults, lifecycle faults) flowing through the one seam.
    // The per-surface divergence lives here (ADR-0042 §"Where the divergence lives"):
    //  - **`Some(sink_for)`** (no caller today): the minted sink is taken as-is, **not**
    //    wrapped in `StampingSink` — a capturing surface stamps from its own structured
    //    time rather than a baked `yymmdd hh:mm:ss.sss` string.
    //  - **`None` sink**: the console `StdioSink` wrapped in the stamping decorator (the
    //    date + `[service]` label are unchanged), or the `JsonSink` under
    //    `--log-format=json`. This is the supervised headless run, and the branch
    //    `validate`/`doctor` construct and drop without emitting.
    // Three build shapes, decoupled (ADR-0059 untangled the old `interactive` bool):
    //  - `tui`     — a capturing factory was supplied (`sink_for` is `Some`); dead today.
    //  - `running` — an actual supervised run: the reporter is bound only then, so
    //    `reporter.is_some()` is the run-vs-hermetic signal. Drives webhook binding and
    //    (with `tui`) the run-log tee — NOT the surface.
    //  - `json`    — the headless structured stream (`--log-format=json`).
    let tui = sink_for.is_some();
    let running = reporter.is_some();
    let json = !tui && matches!(format, LogFormat::Json);
    // The `[service]` label is dropped on JSON (the name is a field) and on a capturing
    // `sink_for` surface (which would carry it out-of-band); the plain console keeps the
    // aligned label.
    let drop_service_label = tui || json;
    // The per-run file-log tee (ADR-0050 §4) rides the **run path**, so every supervised
    // run writes its `run.log` regardless of observation surface; `running`
    // (`reporter.is_some()`) is the run-vs-hermetic signal, not the surface. On each run
    // branch the tee's `primary` is the service's real destination (a supplied `sink_for`
    // sink, or — today, always — the post-tap console/JSON base) and its own inner
    // `StampingSink` stamps the raw line independently into `run.log`. The hermetic
    // `validate`/`doctor` build runs tee-less.
    let (sink, run_log): (
        Arc<dyn afkd_engine::log::LogSink>,
        Option<Arc<afkd_engine::log::RunFileTee>>,
    ) = match sink_for {
        Some(make) => {
            let tee = Arc::new(afkd_engine::log::RunFileTee::new(
                Arc::clone(stamp_clock),
                make(&service.name),
            ));
            (
                Arc::clone(&tee) as Arc<dyn afkd_engine::log::LogSink>,
                Some(tee),
            )
        }
        // Headless / hermetic: JSON emits one object per line (its own `ts` field, so no
        // outer `StampingSink`); Console keeps the `yymmdd hh:mm:ss.sss`-stamped
        // `StdioSink`, byte-for-byte as before. The base sink is then wrapped once with
        // the log-broadcast tap (ADR-0063): when the headless daemon has installed its
        // registry, the same per-service line fans out to attached `afkd top` clients;
        // otherwise (a `Some(make)` build never reaches here, and `validate`/`doctor`
        // leave the global unset) the tap returns the base sink unchanged. The tap sits
        // ABOVE the `StampingSink`/`JsonSink`, so the wire line carries the
        // `[name]`-prefixed text WITHOUT the console date stamp — the client renders its
        // own stamp.
        None => {
            let base: Arc<dyn afkd_engine::log::LogSink> = match format {
                LogFormat::Json => Arc::new(afkd_engine::log::JsonSink::new(
                    &service.name,
                    Arc::clone(stamp_clock),
                )),
                LogFormat::Console => Arc::new(afkd_engine::log::StampingSink::new(
                    Arc::clone(stamp_clock),
                    SupervisedService::stdio_sink(),
                )),
            };
            let tapped = crate::host::tap_log_broadcast(&service.name, base);
            // An actual headless run wraps the tapped base in the same `RunFileTee` the
            // `Some(make)` arm above uses, so `run.log` is written regardless of surface: the
            // tap still sees the raw `[name]` line first (broadcast wire, ADR-0063), then
            // the console/JSON base renders, then the tee's own `StampingSink` writes the
            // stamped copy to `run.log`. The hermetic `validate`/`doctor` build
            // (`reporter` is `None`) stays tee-less and never touches the filesystem.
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
        }
    };

    // The **verbatim child-output** sink (ADR-0059 firehose split): the `run_agent`
    // decoded stream and the `run_cmd` drains route here, while afkd's own records
    // (narration, faults, trigger diagnostics) keep riding `sink` (the tee → stdout +
    // `run.log`). Under a daemon (stdout is not a terminal) the child branch is the
    // tee's file-only half, so the agent firehose lands in `run.log` ONLY and stays out
    // of the journal; by hand (stdout IS a terminal) it stays the whole tee, so
    // child output still prints to the terminal exactly as before. The tee-less
    // `validate`/`doctor` build never fires, so it just reuses the base `sink`.
    let child_sink: Arc<dyn afkd_engine::log::LogSink> = match &run_log {
        Some(tee) => {
            let to_stdout = std::io::stdout().is_terminal();
            let base = child_output_sink(tee, to_stdout);
            if to_stdout {
                // By-hand foreground run: the whole tee (terminal + `run.log`), as today —
                // no daemon registry to fan to.
                base
            } else {
                // Under a daemon the child branch is the tee's file-only half (ADR-0059:
                // firehose off the journal). Tap it with the log broadcast (ADR-0068), so an
                // attached `afkd top` client receives each child line as a `Frame::Log`
                // tagged with its node — the tree-body feature — while `base` (the file half)
                // still excludes the console `base`, so the journal decision is preserved.
                // The `None`-registry path (validate/doctor never reach here; no daemon) is a
                // transparent pass-through.
                crate::host::tap_log_broadcast(&service.name, base)
            }
        }
        None => Arc::clone(&sink),
    };

    // The per-service run-trace seam (ADR-0068), gated EXACTLY as `run.log` above: a real
    // supervised run (`run_log.is_some()`) mints a `JsonlTraceSink` and a per-service
    // `TraceHandle` over it; the hermetic `validate`/`doctor` build keeps the zero-cost
    // no-op handle and no sink. The handle stamps `Opened.at` from the SAME `stamp_clock`
    // the `run.log` tee stamps with, so a node's time and its transcript lines read one
    // instant, and it mints one per-service monotonic id source (shared across
    // `in_parallel` branch clones), as `supervisor.rs` promises. The sink itself is armed
    // with each fire's `trace.jsonl` target by the runner's `PerRunSubdir` path (beside
    // the `run.log` install), so a fire that writes a `run.log` writes a `trace.jsonl`.
    let (trace_sink, trace) = match &run_log {
        Some(_) => {
            let sink = Arc::new(afkd_engine::log::JsonlTraceSink::new());
            // Fan the handle's events through the wire broadcast BEFORE the file sink
            // (ADR-0068): under a headless daemon the tap wraps `sink` in a
            // `BroadcastTraceSink` that forwards to the `JsonlTraceSink` first (so
            // `trace.jsonl` is byte-for-byte unchanged) and then fans each frame to every
            // attached `afkd top` client; under `validate`/`doctor` the global registry is
            // unset and the tap is a pass-through — the wiring is unchanged.
            let handle_sink = crate::host::tap_trace_broadcast(
                &service.name,
                Arc::clone(&sink) as Arc<dyn afkd_engine::trace::TraceSink>,
            );
            let handle = afkd_engine::trace::TraceHandle::new(
                handle_sink,
                &service.name,
                Arc::clone(stamp_clock),
            );
            (Some(sink), handle)
        }
        None => (None, SupervisedService::noop_trace()),
    };

    // The per-service report handle (ADR-0024), bound to the SAME observer Arc and
    // service name the supervisor binds for fire events — so a trigger's own non-fire
    // diagnostics land on the right card without double-counting fires. The no-op handle
    // is used by the `None`-reporter build (`validate`/`doctor`), where the trigger's
    // diagnostics would stay on the console via its default `StdioSink`.
    let report = match reporter {
        Some(r) => afkd_engine::report::ReportHandle::new(Arc::clone(r), &service.name),
        None => afkd_engine::report::ReportHandle::noop(),
    };

    let ctx = ServiceCtx {
        root: service.root.clone(),
        scratch_root: scratch_root(config, service),
        service_name: service.name.clone(),
        sink: Arc::clone(&sink),
        report,
        // The naming clock + file-log tee the vendor `CallerPrepared` triggers mint
        // their per-run dir names and open their `run.log` with (ADR-0050): the same
        // shared clock the sink stamps with, and the run path's tee (`Some` on any
        // supervised run; `None` only on the `validate`/`doctor` build).
        naming_clock: Arc::clone(stamp_clock),
        run_log: run_log.clone(),
        // The per-run trace sink the vendor `CallerPrepared` triggers arm each fire's
        // `trace.jsonl` on (ADR-0068). The SAME `Arc<JsonlTraceSink>` the service's
        // `TraceHandle` fans events to (minted just above) and the same one moved into the
        // keyless runner's `.with_trace_sink` below: only one seam fires per service, so
        // whichever path fires arms/clears the one shared sink. `None` on the
        // `validate`/`doctor` build.
        trace_sink: trace_sink.clone(),
        // A `webhook` trigger binds its shared server only on an actual run
        // (ADR-0055/0059). `running` (`reporter.is_some()`) is
        // that signal; the hermetic `validate`/`doctor` build reaches here with no
        // reporter and must not bind. (Previously keyed off `interactive`, which wrongly
        // left a headless webhook trigger unbound.)
        webhook_bind: running,
    };
    // The run path ignores `built.warnings` (a `monthly` overshoot, ADR-0048): the
    // overshoot is surfaced up-front by `validate_report`, so re-emitting it on run/
    // doctor would double-print — the same documented drop `build_services` applies to
    // the worker warnings.
    let built = factory(&service.trigger.settings, &ctx, process_groups)?;

    // The named confinement policies the engine resolves `in_sandbox NAME` scopes
    // against (ADR-0015 §2) — the shared, prebuilt registry (one construction for
    // the whole config, threaded in by `build_services`): key-blind (each pairs a
    // name with its opaque policy tree). The runner hands it to the interpreter,
    // which pushes a named policy onto the run's confinement stack for an
    // `in_sandbox` body's dynamic extent. There is no per-service seed (ADR-0015 §3).

    // A config with no `in_sandbox` step declares no confinement requirement (no
    // probe); a config that uses one declares a sandbox readiness probe — without
    // naming any construct by kind. `doctor` walks the built graph reading this
    // field; the supervisor ignores it.
    let mut host_requirements: Vec<HostRequirement> = worker_requirements.to_vec();
    for (name, stack) in confinable_stacks(config, service, registry) {
        let req = HostRequirement::Confinable { name, stack };
        if !host_requirements.contains(&req) {
            host_requirements.push(req);
        }
    }

    // The skill-preparation config this service resolves/stages its agents' skills
    // with (ADR-0017 §4/§8): computed once here so it drives BOTH the build-time
    // skill-executable collection below and the runner's `with_skill_prep` (its final
    // use, below). Its search roots depend on `service.root`, which is why collection
    // lives per-service in `build_service` rather than hoisted config-wide.
    let skill_prep = skill_prep_for(service);

    // Declare one `Skill` requirement per DECLARED skill name (ADR-0017 §5): the name
    // must resolve to a source on this host, or nothing is staged and the agent runs
    // without the helper it was configured with — silently, since staging is
    // best-effort. It iterates each agent's `skills` rather than `skill_prep.resolve`
    // precisely because `resolve` DROPS the unresolvable names this exists to catch.
    // `*agents` is `resolved_agents(config)`, so a call-site `worker { skills … }`
    // override rides along as its own agent variant and its typos are caught too.
    // Both inputs are I/O-free (path joins and a compiled-in membership test), so the
    // build stays as hermetic as it is today; the system side does the statting.
    for agent in *agents {
        for skill in &agent.skills {
            // The two physical roots COINCIDE when the service's `work_dir` is the afkd
            // home (both resolve to `<home>/.afkd/skills`) — a common enough layout.
            // Dedupe so the not-ready reason names each tier once instead of listing the
            // same path twice. Resolution is unaffected: first-hit-wins cannot notice an
            // exact duplicate being removed.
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
                bundled: skill_prep.is_bundled(skill),
            };
            if !host_requirements.contains(&req) {
                host_requirements.push(req);
            }
        }
    }

    // Fold each skill-declared executable into this service's host requirements
    // (ADR-0044): resolve every config agent's base skills through the SAME
    // `SkillPrep` the runner stages with, read each resolved skill's
    // `requires-executables` frontmatter, and add an `Executable` probe (verified
    // with `--version`) per program — DEDUPED BY PROGRAM, so the `python3` shared
    // across several skills collapses to one requirement. This is READ-ONLY: it
    // resolves and reads manifests, never links or stages, so `validate`/`doctor`
    // (which reach this via `build_services`) stay hermetic. `doctor` unions +
    // dedupes across every service, so attributing all agents' skill executables to
    // each service yields the correct config-wide verdict. A malformed manifest is a
    // hard load fault (strict-prop), mapped onto the config's own `InvalidSetting` so
    // it fails cleanly rather than silently mis-declaring.
    for agent in *agents {
        for resolved in skill_prep.resolve(&agent.skills, *fs) {
            // Read the skill's `requires-executables` through the source it resolved to
            // (physical root from disk, or the bundled embed's manifest — ADR-0062
            // amendment), so a bundled skill's host needs still surface for doctor/run.
            let programs = skill_prep
                .skill_executables(&resolved, *fs)
                .map_err(|err| ConfigError::InvalidSetting {
                    kind: "skill".to_string(),
                    key: SKILL_REQUIRES_EXECUTABLES_KEY.to_string(),
                    line: 0,
                    problem: format!("{} ({})", err.problem(), err.dir().display()),
                })?;
            for program in programs {
                let already = host_requirements.iter().any(|r| {
                    matches!(r, HostRequirement::Executable { program: p, .. } if *p == program)
                });
                if !already {
                    host_requirements.push(HostRequirement::Executable {
                        program,
                        probe_args: vec![SKILL_PROBE_ARG.to_string()],
                    });
                }
            }
        }
    }

    // The service's line prefix. The console build keeps the `[name]` label aligned to
    // the config-wide column so every service's message text starts in the same place;
    // the JSON build (like a capturing `sink_for` surface) drops the `[service]` segment
    // entirely, carrying the name out-of-band instead (ADR-0042). The `[source]`/narration
    // tags survive either way — they are appended *after* this prefix.
    let prefix = service_prefix(drop_service_label, &service.name, *name_width);

    // The per-fire captured-output payload for a `run_agent` worker (ADR-0027): the
    // **child-output** sink (`child_sink`, the verbatim branch) plus the service's
    // rendered prefix bytes, so an agent's decoded turn-by-turn output streams into the
    // very ring the `run_cmd` drains use, byte-aligned. Built **unconditionally** (both
    // branches, like `narration` below): the supervised run streams it to `run.log` (and,
    // by hand, the terminal) and out to attached clients — so a headless `run_agent`
    // narrates its progress live instead
    // of sitting silent from `[RUN]` to `[OK]` (ADR-0058), but under a daemon the
    // firehose stays off the journal (ADR-0059). The hermetic `validate`/`doctor` build
    // constructs and drops it without ever firing, so the unconditional `Some` is inert
    // there (its `child_sink` is just the base `sink`).
    let captured_output = Some(afkd_engine::log::CapturedOutput {
        sink: Arc::clone(&child_sink),
        prefix: Arc::from(prefix.as_bytes()),
        // The per-service capture carries no node; the interpreter stamps each `run_agent`'s
        // own node onto the clone it hands the worker task (ADR-0068).
        node: None,
    });

    // The per-service NARRATION channel (the service-log overhaul) — the same `Arc`
    // sink plus the service's prefix, built **unconditionally** (both branches), like
    // `captured_output` above: the stamped sink is the console `StdioSink` (or the
    // `JsonSink`), so the interpreter's tagged step lines reach the console under a bare
    // `afkd`, its `run.log`, and every attached client alike.
    let narration = afkd_engine::log::CapturedOutput {
        sink: Arc::clone(&sink),
        prefix: Arc::from(prefix.as_bytes()),
        node: None,
    };

    // The service's "program" (body + the registries its steps resolve names
    // against), grouped so the always-together values travel as one. The `env`
    // baseline rides along (ADR-0023).
    let def = ServiceDef {
        on_trigger: wrap_service_sandbox(&service.sandbox, &service.on_trigger),
        workflows: config.workflows.clone(),
        agents: agents.to_vec(),
        env: service.env.clone(),
    };

    let runner = if built.prepares_scratch {
        ServiceRunner::with_scratch_policy(
            Arc::clone(router),
            Arc::clone(process_groups),
            &service.root,
            def,
            ScratchPolicy::CallerPrepared,
            prefix,
        )
    } else {
        // The keyless path (interval/daily/hourly/watch/monthly and the `none` `t`): the
        // on-demand signal (ADR-0050 §6a) rides `built.manual` set by the `none` factory,
        // so the naming layer emits `-m` for an on-demand fire and nothing for the others.
        ServiceRunner::with_scratch_policy(
            Arc::clone(router),
            Arc::clone(process_groups),
            &service.root,
            def,
            ScratchPolicy::PerRunSubdir {
                manual: built.manual,
            },
            prefix,
        )
    }
    .with_sandboxes(registry.to_vec())
    // Inject the skill-preparation config (ADR-0017 §4/§8 Revision §2): the search
    // roots + the providers' `kind → staging-subdir` declarations, the same way the
    // sandbox registry is injected. A config that names no skills is unaffected
    // (resolution finds nothing, stages nothing). Reuses the `skill_prep` built above
    // for the ADR-0044 executable collection — one construction, two consumers.
    .with_skill_prep(skill_prep)
    // Honour the service's `persist_runs` opt-out (default `true`): with `false`, a
    // successful keyless fire deletes its own run dir at teardown, keeping a faulted one.
    // A run-time-teardown concern that lives only on the runner (unrelated to the
    // `SupervisedService.autostart` boot flag).
    .with_persist_runs(service.persist_runs)
    // …and, for that same opt-out, move its LIVE scratch off the persistent tree
    // entirely: an opted-out keyless service mints each run under the OS temp dir, so
    // `<home>/.afkd/runs/<service>/` is never created for it (a faulted run is relocated
    // back onto the persistent tree by the runner's teardown). Only the keyless path —
    // a `CallerPrepared` vendor trigger mints and owns its own dir, which neither the
    // reap nor this redirect governs.
    .with_ephemeral_scratch_root(
        (!service.persist_runs && !built.prepares_scratch)
            .then(|| ephemeral_scratch_root(&std::env::temp_dir(), service)),
    );

    // The base context the supervisor's `init`/`cleanup` runs (ADR-0012 §2/§4)
    // derive from — built the SAME way the trigger's base is (the service root as
    // working dir, the service scratch root). The base is unsandboxed (ADR-0015 §3);
    // an `in_sandbox` scope inside a lifecycle body pushes its policy per the §2 rule.
    let lifecycle_base = RunContext::new(
        service.root.clone(),
        scratch_root(config, service),
        RunToken::new(format!("{}-lifecycle", service.name)),
    );

    // Route the command runner's prefixed `run_cmd` output through the SAME sink minted
    // above (ADR-0027). One sink per service (not one per consumer): the runner, the
    // supervisor fault path, and the trigger drive path all share this `Arc`, so a
    // service's whole output lands in one stream. The base is the default console
    // `StdioSink`, but this `sink` is the stamping decorator wrapping it, so the service's
    // `run_cmd` output is timestamp-prefixed (only the inner `StdioSink` bytes are
    // unchanged).
    let runner = runner
        .with_sink(Arc::clone(&sink))
        // Divert the runner's **verbatim** `run_cmd` child drains to the child-output
        // sink (ADR-0059): under a daemon that is the tee's file-only branch, so the
        // firehose lands in `run.log` only while the `[RUN]`/`[OK]` narration keeps
        // riding `sink` to the journal; by hand it is the whole tee (terminal + file).
        .with_output_sink(Arc::clone(&child_sink))
        // Stamp the per-fire captured-output payload so a `run_agent` worker streams
        // its decoded output into the same console stream as `run_cmd` (ADR-0027/0058),
        // so a headless agent run is not silent. The streamed lines share the same
        // timestamp-prefixed sink (only the inner `StdioSink` bytes are unchanged).
        .with_worker_capture(captured_output)
        // Stamp the per-service narration channel (the service-log overhaul), shared
        // with the worktree adapter, so the interpreter's tagged step start/result
        // lines and the real git-command lines ride the one stamped sink.
        .with_narration(Some(narration))
        // Qualify the two repo-global worktree namespaces (branch + dir) with this
        // service's name so two services sharing a `work_dir` and firing the same
        // second — thus minting the SAME run token (Interval/Manual are not service-
        // qualified) — can never reset or remove each other's live checkout. This is
        // the single per-service builder used by both boot and reload, so one line
        // covers every worktree-minting path (mirrors the per-service scratch root).
        .with_worktree_namespace(&service.name)
        // The keyless run-name clock + file-log tee (ADR-0050): the same shared clock
        // the sink stamps with (so a run's dir name and its log stamps read one
        // instant), and the run path's tee the `PerRunSubdir` arm installs each fire's
        // `run.log` into (`None` only on the `validate`/`doctor` build).
        .with_naming_clock(Arc::clone(stamp_clock))
        .with_run_log(run_log)
        // Arm the run-trace seam under the same gate as `run.log` (ADR-0068): the keyless
        // `PerRunSubdir` path opens each fire's `trace.jsonl` on this sink beside the
        // `run.log`, lazily on the first node; `None` on the `validate`/`doctor` build.
        .with_trace_sink(trace_sink)
        // Register every fire's run token in the shared registry the supervisor's Force
        // arm reads (ADR-0026), so a force-stop can SIGKILL a wedged service's in-flight
        // child group. The **same** `Arc` the Supervisor is handed (via `build_first`);
        // inert on the `validate`/`doctor` build (a throwaway registry, no fire runs).
        .with_active_runs(Arc::clone(active_runs));

    Ok(SupervisedService {
        name: service.name.clone(),
        // ADR-0043: carry the validated boot-arming flag onto the recipe. Read only at
        // boot (`arm_all`); the reload recipe carries it too but it is not consulted on
        // reload.
        autostart: service.autostart,
        trigger: built.trigger,
        runner: Arc::new(runner),
        clock: Arc::new(SystemClock::new()),
        init: wrap_service_sandbox(&service.sandbox, &service.init),
        cleanup: wrap_service_sandbox(&service.sandbox, &service.cleanup),
        lifecycle_base,
        host_requirements,
        sink,
        // The per-service run-trace handle (ADR-0068): a real handle over the
        // `JsonlTraceSink` on any supervised run (so a fire's node tree is written to
        // `trace.jsonl`), or the zero-cost no-op handle on the `validate`/`doctor` build
        // (`run_log`/`trace_sink` are `None`). The supervisor's `ReportingRunner::stamp`
        // puts this onto every fire/lifecycle context.
        trace,
    })
}

/// Desugar the service-level `sandbox NAME` property (ADR-0015 §2) for one lifecycle
/// body: `None` ⇒ the body unchanged (byte-for-byte today's service); `Some(name)` ⇒
/// the body wrapped in a single **outermost** `in_sandbox NAME`. This is the one
/// place the property becomes runtime confinement — at construction — so nothing
/// downstream learns a new concept: `init`, `run`, and `cleanup` each pass through
/// here identically, and because the result is a genuine [`Step::InSandbox`], the
/// interpreter's existing confinement-stack push handles it and it composes via the
/// meet with any inner `in_sandbox` (the property is the outermost scope, so nesting
/// still only narrows — never widens).
fn wrap_service_sandbox(sandbox: &Option<String>, body: &[Step]) -> Vec<Step> {
    match sandbox {
        None => body.to_vec(),
        Some(name) => vec![Step::InSandbox {
            name: name.clone(),
            body: body.to_vec(),
        }],
    }
}

/// The central base every service's run tree hangs under, before the per-service
/// segment (ADR-0050 §2/§6b). A pure seam — the env read (`home_dir()`) lives in
/// [`scratch_root`], so this stays deterministically testable:
/// 1. An explicit `runs_dir "<path>"` directive wins, used **verbatim** (already
///    const-substituted, so `@{HOME}` is resolved) — every service's runs relocate
///    wholesale under it.
/// 2. Otherwise the afkd `home` anchor's `.afkd/runs` (the default): runs collect
///    under one central `<home>/.afkd/runs/` instead of scattering across each
///    service's `work_dir`.
/// 3. With **no** home anchor (an explicit `[PATH]` config with `$HOME`/`$AFKD_HOME`
///    unset — never hit on the default-config path, which faults `HomeUnset` first),
///    fall back to the legacy `service_root/.afkd/runs` so runs stay functional.
fn runs_base(config: &Config, home: Option<&Path>, service_root: &Path) -> PathBuf {
    if let Some(setting) = &config.runs_dir {
        PathBuf::from(&setting.value)
    } else if let Some(home) = home {
        home.join(RUNS_SUBDIR)
    } else {
        service_root.join(RUNS_SUBDIR)
    }
}

/// The per-service scratch root (the per-run/per-attempt subdir is created beneath
/// it): `<runs-base>/<service>` (ADR-0050 §2/§6b), where the base is the central,
/// configurable [`runs_base`] — **not** the disposable per-run worktree copy (§2) —
/// so a finished run's scratch dir — `run.log` included — persists on disk to be
/// inspected, and the per-service segment keeps two services sharing a base from
/// colliding on an identical run name (§6b). The segment is the service name encoded
/// by [`afkd_config::name_segment`] (`::` → `__`), collisions included.
///
/// A `persist_runs false` service mints its **live** scratch under
/// [`ephemeral_scratch_root`] instead, and this stays the destination its *faulted* runs
/// are relocated onto — the persistent place a human looks for a failure.
fn scratch_root(config: &Config, service: &Service) -> std::path::PathBuf {
    runs_base(config, home_dir().as_deref(), &service.root).join(name_segment(&service.name))
}

/// The **ephemeral** per-service scratch base a `persist_runs false` service's keyless
/// runs are minted under: `<temp>/afkd/runs/<service>` — the pre-ADR-0050 anchor, so an
/// opted-out service's live scratch rides the temp dir's tmpfs and `<home>/.afkd/runs/`
/// is never created for it at all. `temp` is a parameter, not an `env::temp_dir()` read
/// (the same pure-seam convention `runs_base` and `tracefile` follow — the env read lives
/// in the one caller), so this is deterministically testable.
///
/// A `runs_dir` directive does **not** enter here: it repoints the *persistent* base, and
/// an opted-out service's live scratch is not persistent. `runs_dir` still governs where
/// a *faulted* opted-out run is relocated to, via [`scratch_root`]. The service segment is
/// [`afkd_config::name_segment`]'s encoding, as on the persistent side.
fn ephemeral_scratch_root(temp: &Path, service: &Service) -> std::path::PathBuf {
    temp.join(TEMP_RUNS_SUBDIR)
        .join(name_segment(&service.name))
}

/// Assemble the skill-preparation config the engine resolves/stages/grants an
/// agent's skills with (ADR-0017 §4/§8, Revision §2): the **search roots** (in
/// precedence order) and the **`kind → staging-subdir` map** declared by each worker
/// provider, injected into the interpreter the same way the sandbox registry is.
///
/// The two **physical** roots are the ADR-0017 §5 spellings behind the call-site
/// constants ([`PROJECT_SKILLS_SUBDIR`], [`SKILLS_SUBDIR_LEAF`]), resolved per
/// service, in precedence order (project → user; an earlier root of the same name
/// shadows a later):
/// 1. `<service root>/.afkd/skills` — a project-local dir afkd *searches* (not
///    afkd-owned committed content — ADR-0019 §4).
/// 2. `<home>/.afkd/skills` — the user's tier, machine-local, where `<home>` is the
///    [`home_dir`] anchor (`$AFKD_HOME` if set, else `$HOME`; ADR-0020 §9). The
///    bootstrap does **not** create it (ADR-0062 §13) — it exists only once the user
///    (or `afkd unpack-skills`) puts something there, and an absent root is simply
///    skipped, exactly like root 1. Overrides dropped here win over the bundled
///    default. Omitted if no home anchor is set.
///
/// Beneath both, the compiled-in bundled skills are attached as the **lowest-precedence
/// virtual root** (ADR-0062 amendment): [`bootstrap::embedded_skills`] is consulted only
/// after the physical roots miss, so an override always shadows a bundled skill, and a
/// resolved bundled skill is extracted from the embed into scratch (no persistent
/// `skills_system` tier).
///
/// The staging-subdir map reads each provider's standalone declaration (the
/// ADR-0014 pattern): the claude provider declares a scratch-relative plugin dir
/// ([`afkd_claude::skill_staging_subdir`]); a worker kind with no skills concept
/// declares nothing, so its agents' skill staging is a no-op. The app is the one
/// place that names a vendor declaration, exactly as it is the one place that names
/// a vendor provider. The engine stages each resolved skill flat under
/// `<scratch>/<staging-subdir>/skills/<flat>` — never under `working_dir` or
/// `.claude/` (ADR-0019 §2/§5).
fn skill_prep_for(service: &Service) -> afkd_engine::skills::SkillPrep {
    let mut roots: Vec<PathBuf> = vec![service.root.join(PROJECT_SKILLS_SUBDIR)];
    if let Some(home) = home_dir() {
        let afkd_home = home.join(AFKD_HOME_SUBDIR);
        // Root 2 (user tier): precedence project → user, so a project-local skill
        // shadows a user one. Home-anchored, so omitted with no anchor.
        roots.push(afkd_home.join(SKILLS_SUBDIR_LEAF));
    }
    let mut staging_subdirs: HashMap<String, PathBuf> = HashMap::new();
    // The vendor providers' skill-staging declarations (ADR-0017 Revision §2): the
    // claude provider declares its scratch-relative plugin subdir; a kind that
    // declares none is simply absent.
    staging_subdirs.insert(
        afkd_claude::WORKER_KIND.to_string(),
        afkd_claude::skill_staging_subdir().to_path_buf(),
    );
    // Attach the compiled-in bundled skills as the lowest-precedence virtual root
    // (ADR-0062 amendment): the app owns `include_dir!`, the engine stays embed-blind.
    afkd_engine::skills::SkillPrep::new(roots, staging_subdirs)
        .with_bundled(bootstrap::embedded_skills())
}

/// Assemble the **name → opaque policy** registry the engine resolves an
/// `in_sandbox NAME` scope against (ADR-0015 §2) — **key-blind**: each entry pairs
/// a top-level `sandbox` name with its policy tree moved whole into an opaque
/// [`SandboxPolicy`]. The app reads **no** intent key; the `afkd-sandbox`
/// algebra interprets the keys when the chokepoint composes the stack (ADR-0011
/// §6). The registry holds every *defined* sandbox; an unused one is simply never
/// looked up at run time.
pub(crate) fn sandbox_registry(sandboxes: &[Sandbox]) -> Vec<(String, SandboxPolicy)> {
    sandboxes
        .iter()
        .map(|s| (s.name.clone(), SandboxPolicy::new(s.policy.clone())))
        .collect()
}

/// The distinct confinement [`SandboxStack`]s a `service` **actually applies** via
/// `in_sandbox` scopes in its reachable bodies (ADR-0015 §2), each as a
/// single-element stack the platform backend must be able to confine on this host
/// (ADR-0014 §7). This is the doctor-only readiness gathering: it walks the
/// constructed graph — the service's `init`/`on_trigger`/`cleanup` plus every
/// `workflow` reachable through `run_workflow` — for `in_sandbox NAME` steps,
/// resolves each named policy through `registry`, and yields one stack per
/// distinct policy used.
///
/// A service with no `in_sandbox` anywhere yields **nothing** (no probe); one that
/// uses `in_sandbox` yields a sandbox readiness probe. No construct is named by
/// kind: the walk dispatches on `Step` shape, exactly as the break-in-parallel and
/// retuning walks do. Each named policy resolves through the *opaque* registry — no
/// intent key is read here (that is the `afkd-sandbox` algebra's job, ADR-0011
/// §6); the system-side probe asks the backend for a dry-run.
///
/// Each yielded stack is paired with the `in_sandbox NAME` that selected it, so the
/// policy name rides the `Confinable` requirement through to `doctor` (which names
/// each sandbox check by its policy). Callers that only need a yes/no
/// ([`uses_in_sandbox`]) just test emptiness.
fn confinable_stacks(
    config: &Config,
    service: &Service,
    registry: &[(String, SandboxPolicy)],
) -> Vec<(String, SandboxStack)> {
    let mut names: Vec<String> = Vec::new();
    let mut seen_workflows: Vec<&str> = Vec::new();
    // The whole-service `sandbox NAME` property is sugar over an outermost
    // `in_sandbox NAME` around every body (ADR-0015 §2). A service confined *only*
    // via the property still applies that policy, so `doctor` must probe it too —
    // fold the name in as if a top-level `in_sandbox` referenced it.
    if let Some(name) = &service.sandbox {
        names.push(name.clone());
    }
    for body in [&service.init, &service.on_trigger, &service.cleanup] {
        collect_in_sandbox_names(body, config, &mut names, &mut seen_workflows);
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

/// Whether a `service` **applies** any sandbox — i.e. its reachable bodies use an
/// `in_sandbox` scope referencing a defined policy (ADR-0015 §2). The run-time
/// confiner selection (fail-closed) and the doctor gathering share this one
/// key-blind reachability fact, so a service is "sandboxed" by the same definition
/// in both. `registry`-resolved names are filtered, so an `in_sandbox` to an
/// undefined name (already a load-time fault) does not count here.
///
/// Takes the **prebuilt** name→policy registry so the caller computes it **once**
/// (via [`sandbox_registry`]) and reuses it across every service, rather than
/// rebuilding it per service — `select_confiner` walks all services, so building
/// the registry inside this per-service call would be O(services × sandboxes)
/// registry constructions for no behavioral difference.
pub(crate) fn uses_in_sandbox(
    config: &Config,
    service: &Service,
    registry: &[(String, SandboxPolicy)],
) -> bool {
    !confinable_stacks(config, service, registry).is_empty()
}

/// Walk `steps` (and every nested body, plus `run_workflow` targets) appending the
/// distinct `in_sandbox` names used. `seen_workflows` guards against a
/// `run_workflow` reference cycle so the walk terminates.
fn collect_in_sandbox_names<'a>(
    steps: &'a [Step],
    config: &'a Config,
    names: &mut Vec<String>,
    seen_workflows: &mut Vec<&'a str>,
) {
    for step in steps {
        match step {
            Step::InSandbox { name, body } => {
                if !names.contains(name) {
                    names.push(name.clone());
                }
                collect_in_sandbox_names(body, config, names, seen_workflows);
            }
            // `if` has two bodies: an `in_sandbox` inside an `else` branch counts too.
            Step::If {
                body, else_body, ..
            } => {
                collect_in_sandbox_names(body, config, names, seen_workflows);
                collect_in_sandbox_names(else_body, config, names, seen_workflows);
            }
            Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InParallel { body }
            // Dead post-expansion (the loop pass leaves no `foreach` in a lowered
            // `Config`), but recurse the body so a sandbox reachable only through a
            // loop still counts even if that invariant ever regresses — confinement
            // selection fails *open* on an under-report (ADR-0011 §5), so this walk
            // matches the hardening [`collect_reachable_refs`] already carries.
            | Step::ForEach { body, .. } => {
                collect_in_sandbox_names(body, config, names, seen_workflows);
            }
            // `in_env` is a body-bearing wrapper too: an `in_sandbox` nested inside
            // an `in_env` must still be reached (ADR-0023).
            Step::InEnv { body, .. } => {
                collect_in_sandbox_names(body, config, names, seen_workflows);
            }
            // Descend into a `run_workflow` target once (the `seen` guard breaks a
            // reference cycle so the walk terminates).
            Step::RunWorkflow { name } if !seen_workflows.contains(&name.as_str()) => {
                seen_workflows.push(name);
                if let Some(wf) = config.workflows.iter().find(|w| &w.name == name) {
                    collect_in_sandbox_names(&wf.steps, config, names, seen_workflows);
                }
            }
            _ => {}
        }
    }
}

/// The exit intent of a completed invocation, mapped by the binary to a process
/// exit code (ADR-0003). Kept here so exit policy is unit-testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A mode ran and succeeded (version/help printed, or run wound down cleanly).
    /// The `afkd_quit` step drains the daemon and exits through here (exit 0); the
    /// process manager (`Restart=always`) relaunches it into the new binary.
    Success,
    /// A mode ran but failed, config could not load, or an unexpected error
    /// reached the top boundary.
    Failure,
    /// No mode was named (usage shown), or unrecognized words were given.
    Usage,
    /// `doctor` ran on a valid config but the host is **not ready** (≥1 readiness
    /// probe failed or was indeterminate, ADR-0014 §6/§8) — exit 3, distinct from
    /// a config fault (exit 1): the config is fine, the box is not provisioned.
    NotReady,
    /// A second keyboard interrupt forced an immediate quit during run mode.
    Interrupted,
}

impl Outcome {
    /// The numeric process exit code this outcome maps to.
    pub fn exit_code(&self) -> u8 {
        match self {
            Outcome::Success => 0,
            Outcome::Failure => 1,
            Outcome::Usage => 2,
            // Config valid but host not ready (ADR-0014 §8) — deliberately distinct
            // from 1 (config invalid) so automation routes the two to their owners.
            Outcome::NotReady => 3,
            Outcome::Interrupted => 130,
        }
    }
}

/// A held single-instance lock: an advisory exclusive `flock` on the per-**home**
/// run-lock file `~/.afkd/lock`, released when this guard is dropped (or the
/// process exits and its fds close — so a crash releases it too). The file also
/// carries the holder's **pid**, written on acquire, so a rival's refusal and
/// `afkd status` can name the running process.
///
/// The lock keys on the afkd **home** (ADR-0059, per the operator's choice): only
/// one `afkd` supervises a given `~/.afkd` at a time, whatever config it loads, so a
/// second `afkd` in that home refuses. It guards the headless daemon path in
/// particular: unattended there is no TUI to reveal a running supervisor, two would
/// double-fire every trigger and race the same forge claim, and the per-home status
/// snapshot + claim journal (ADR-0059) assume a single writer.
#[derive(Debug)]
pub struct InstanceLock {
    _file: std::fs::File,
    path: PathBuf,
}

impl InstanceLock {
    /// The lock file this guard holds (for a diagnostic message).
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Why an [`InstanceLock`] could not be acquired.
#[derive(Debug)]
pub enum InstanceLockError {
    /// Another `afkd` already holds the home run-lock — a supervisor is already
    /// running in this home. Carries the lock path and the holder's pid (if it could
    /// be read) for the operator message.
    AlreadyRunning {
        /// The run-lock path the rival holds.
        path: PathBuf,
        /// The holder's pid, read from the lock file (`None` if unreadable/blank).
        pid: Option<u32>,
    },
    /// No home anchor is set (neither `$AFKD_HOME` nor `$HOME`), so the home run-lock
    /// path cannot be formed.
    HomeUnset,
    /// The lock file could not be created or locked (a permissions / I/O fault).
    Io(std::io::Error),
}

impl std::fmt::Display for InstanceLockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InstanceLockError::AlreadyRunning { path, pid } => {
                let who = match pid {
                    Some(pid) => format!(" (pid {pid})"),
                    None => String::new(),
                };
                write!(
                    f,
                    "another afkd is already running in this home{who} (lock held on {}); \
                     stop it first",
                    path.display()
                )
            }
            InstanceLockError::HomeUnset => write!(
                f,
                "neither $AFKD_HOME nor $HOME is set; cannot locate the afkd home to lock"
            ),
            InstanceLockError::Io(err) => {
                write!(f, "could not acquire the single-instance lock: {err}")
            }
        }
    }
}

impl std::error::Error for InstanceLockError {}

/// Acquire the per-home single-instance run-lock (ADR-0058/0059). Locks
/// `~/.afkd/lock` with an advisory `flock` held for the process lifetime, and
/// writes this process's pid into it. A crash releases the `flock` (the kernel
/// closes the fd), so there is nothing to clean up on the next start; the stale pid
/// bytes are harmless (the `flock`, not the bytes, is the source of truth).
///
/// Returns the held [`InstanceLock`] (keep it alive for the whole run), or
/// [`InstanceLockError::AlreadyRunning`] — carrying the running pid — when another
/// `afkd` holds it.
pub fn acquire_instance_lock() -> Result<InstanceLock, InstanceLockError> {
    let home = paths::afkd_home_dir().map_err(|_| InstanceLockError::HomeUnset)?;
    acquire_instance_lock_at(&home)
}

/// The env-free core of [`acquire_instance_lock`]: lock `<home>/lock`. Split so
/// the lock semantics are unit-testable against a temp home without mutating the
/// process environment.
fn acquire_instance_lock_at(home: &Path) -> Result<InstanceLock, InstanceLockError> {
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
    match file.try_lock() {
        Ok(()) => {
            // We hold the lock: stamp our pid so a rival's refusal and `afkd status`
            // can name us. Truncate-then-write (best-effort — a write fault does not
            // void the lock we already hold).
            let _ = file.set_len(0);
            let _ = (&file).write_all(format!("{}\n", std::process::id()).as_bytes());
            let _ = (&file).flush();
            Ok(InstanceLock {
                _file: file,
                path: lock_path,
            })
        }
        Err(std::fs::TryLockError::WouldBlock) => Err(InstanceLockError::AlreadyRunning {
            pid: read_lock_pid(&lock_path),
            path: lock_path,
        }),
        Err(std::fs::TryLockError::Error(err)) => Err(InstanceLockError::Io(err)),
    }
}

/// The pid of the `afkd` currently supervising this home, or `None` if none is
/// running (ADR-0059) — the liveness probe `afkd status` uses. Opens the run-lock
/// **non-destructively** and tries the `flock`: if it acquires (then immediately
/// releases), no daemon holds it → `None`; if it would block, a daemon is live →
/// `Some(pid)` read from the file. A missing lock file / unset home is also `None`.
pub fn running_instance_pid() -> Option<u32> {
    running_instance_pid_at(&paths::afkd_home_dir().ok()?)
}

/// The env-free core of [`running_instance_pid`]: probe `<home>/lock`.
fn running_instance_pid_at(home: &Path) -> Option<u32> {
    let lock_path = home.join(paths::RUN_LOCK_FILENAME);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .open(&lock_path)
        .ok()?;
    match file.try_lock() {
        // We got the lock ⇒ nobody holds it ⇒ not running. Release at once (drop).
        Ok(()) => {
            let _ = file.unlock();
            None
        }
        // Contended ⇒ a live daemon holds it; read its stamped pid.
        Err(std::fs::TryLockError::WouldBlock) => read_lock_pid(&lock_path),
        Err(std::fs::TryLockError::Error(_)) => None,
    }
}

/// Read the pid stamped in the run-lock file (best-effort; `None` on any fault or a
/// blank/garbled file).
fn read_lock_pid(lock_path: &Path) -> Option<u32> {
    std::fs::read_to_string(lock_path).ok()?.trim().parse().ok()
}

/// The per-home status-snapshot path, `~/.afkd/status.json` (ADR-0059).
pub fn status_file_path() -> Result<PathBuf, DefaultConfigPathError> {
    Ok(paths::afkd_home_dir()?.join(paths::STATUS_FILENAME))
}

/// The per-home claim-journal path, `~/.afkd/claims.json` (ADR-0059).
pub(crate) fn claim_journal_path() -> Result<PathBuf, DefaultConfigPathError> {
    Ok(paths::afkd_home_dir()?.join(paths::CLAIM_JOURNAL_FILENAME))
}

/// The per-home control-socket path, `~/.afkd/sock` (ADR-0060 §4). `pub` so the
/// `afkd top` client card can resolve the same default local endpoint the daemon binds.
pub fn socket_path() -> Result<PathBuf, DefaultConfigPathError> {
    Ok(paths::afkd_home_dir()?.join(paths::SOCKET_FILENAME))
}

/// Repo-wide proptest sample count: every `proptest!` block in this crate draws this
/// many cases, four times proptest's stock 256. `PROPTEST_CASES` overrides it — the
/// `proptest!` macro passes its config expression through
/// [`proptest::test_runner::contextualize_config`], which reads the environment last —
/// so a deep-fuzz CI job can dial it up without touching the source.
#[cfg(test)]
pub(crate) const DEFAULT_PROPTEST_CASES: u32 = 1024;

// The reload-staleness spec (ADR-0028 amendment): the Axis 1–6 matrix over `reconcile`
// and `effective_def`. A sibling test module rather than a `mod tests` section — it is
// long, and it is the specification of a correctness property, not of this file.
#[cfg(test)]
mod reconcile_matrix;

// The surface-parity guardrails (see the module docs): peek↔tree label parity and
// backfill↔live tree parity over one shared adversarial fixture. A sibling test module
// because it is the specification of a cross-surface invariant, not of this file.
#[cfg(test)]
mod parity;

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_config::MemoryLoader;

    // The bootstrap concern moved to the sibling `bootstrap` module (ADR-0020 §3/§4);
    // its `pub(crate)` seeding entry points are reached by path here. `bootstrap_home`
    // / `BootstrapError` ride the crate-root re-export via `use super::*`.
    use crate::bootstrap::{bootstrap_into, bundled_skills, CONFIG_TEMPLATE};

    /// ADR-0042: the interactive surface drops the `[service]` segment (an empty
    /// prefix, so the `[source]`/tag that follows starts at column 0), while the
    /// non-interactive (`None`-sink) surface keeps the aligned `[service]` label padded
    /// to the config-wide width. The named seam that makes the per-surface choice
    /// provable without the whole builder.
    #[test]
    fn service_prefix_diverges_by_surface() {
        assert_eq!(service_prefix(true, "svc", 8).as_bytes(), b"");
        // width 8 − name 3 = 5 pad spaces, plus the one field separator = 6 trailing.
        assert_eq!(service_prefix(false, "svc", 8).as_bytes(), b"[svc]      ");
    }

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

    /// One shipped example config and the contract it must honour. Keep in
    /// lockstep with the files under `examples/` — `every_shipped_example_config_is_a_tested_contract`
    /// asserts the directory and this table name the same set, so a newly shipped
    /// `.conf` that is not listed here fails the build (the data-driven
    /// guarantee). The trigger kinds are read verbatim from each file's
    /// `trigger <kind>` token, the same word the model stores (`*_KIND` above).
    struct ExpectedConfig {
        /// Path relative to the `examples/` root (e.g. `"afkd.conf"`,
        /// `"gallery/02-interval-job.conf"`).
        file: &'static str,
        disposition: Disposition,
    }

    /// What a shipped `.conf` is, and so which assertions apply to it.
    enum Disposition {
        /// Declares ≥1 service: the expected trigger kind of each service, in
        /// declaration order (the load-bearing per-service assertion).
        Standalone(&'static [&'static str]),
        /// No service; designed to be `include`d. Asserted to load and to be
        /// spliced into its including config.
        Fragment {
            /// The standalone config (relative to the examples root) that
            /// `include`s this fragment and into which it must splice.
            included_by: &'static str,
        },
        /// A full **reference dump** a user reads and copies from: it loads and
        /// validates clean, declares **no** service, and is `include`d by no one.
        /// `keys.conf` is the first of the class (it documents every keybinding at
        /// its default); asserted to load, validate, and be service-less.
        Reference,
    }

    /// Every config shipped under `examples/`, with the contract it must honour.
    /// This is the single source of truth for *what we ship and expect*; the
    /// directory walk in the test is checked against it, so an added or removed
    /// file is caught. The ADR rationale once carried by the per-file example
    /// tests now lives here:
    /// - `afkd.conf` (`include`s `agents.conf`) is the canonical service set
    ///   spanning the braced-lifecycle trigger kinds (ADR-0006 Q-2: braced lifecycle
    ///   form). `monthly` (ADR-0048) is exercised by `gallery/19-monthly-report.conf`
    ///   rather than added here.
    /// - `gallery/08-service-lifecycle.conf` exercises the migrated
    ///   `delete_file "…" { force true }` idiom and an `if`-guarded `init`
    ///   (ADR-0033 §6).
    /// - `gallery/11-gitea-workflow.conf` pairs a `gitea` issue trigger with the
    ///   bundled `gitea` write-back skill (ADR-0031).
    /// - `gallery/17-github-workflow.conf` is the GitHub counterpart, pairing a
    ///   `github` issue + `github_pr_review` trigger with the bundled `github`
    ///   write-back skill (ADR-0041).
    /// - `gallery/18-gitlab-workflow.conf` is the GitLab counterpart, pairing a
    ///   `gitlab` issue + `gitlab_mr_review` trigger with the bundled `gitlab`
    ///   write-back skill (ADR-0041).
    const SHIPPED_EXAMPLES: &[ExpectedConfig] = &[
        ExpectedConfig {
            file: "afkd.conf",
            disposition: Disposition::Standalone(&[
                "trello", "interval", "daily", "hourly", "fswatch",
            ]),
        },
        ExpectedConfig {
            file: "agents.conf",
            disposition: Disposition::Fragment {
                included_by: "afkd.conf",
            },
        },
        ExpectedConfig {
            file: "keys.conf",
            disposition: Disposition::Reference,
        },
        ExpectedConfig {
            file: "gallery/01-trello-workflow.conf",
            disposition: Disposition::Standalone(&["trello"]),
        },
        ExpectedConfig {
            file: "gallery/02-interval-job.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/03-daily-schedule.conf",
            disposition: Disposition::Standalone(&["daily"]),
        },
        ExpectedConfig {
            file: "gallery/04-hourly-window.conf",
            disposition: Disposition::Standalone(&["hourly"]),
        },
        ExpectedConfig {
            file: "gallery/05-watch-rebuild.conf",
            disposition: Disposition::Standalone(&["fswatch"]),
        },
        ExpectedConfig {
            file: "gallery/06-sandbox.conf",
            disposition: Disposition::Standalone(&["interval", "interval"]),
        },
        ExpectedConfig {
            file: "gallery/07-worktree.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/08-service-lifecycle.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/09-named-agent-override.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/10-shared-workflow.conf",
            disposition: Disposition::Standalone(&["daily", "fswatch"]),
        },
        ExpectedConfig {
            file: "gallery/11-gitea-workflow.conf",
            disposition: Disposition::Standalone(&["gitea", "gitea_pr_review"]),
        },
        ExpectedConfig {
            file: "gallery/12-include.conf",
            disposition: Disposition::Standalone(&["daily"]),
        },
        ExpectedConfig {
            file: "gallery/shared-agents.conf",
            disposition: Disposition::Fragment {
                included_by: "gallery/12-include.conf",
            },
        },
        ExpectedConfig {
            file: "gallery/13-environment.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/14-parallel.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/15-background-service.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/16-control-flow.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/17-github-workflow.conf",
            disposition: Disposition::Standalone(&["github", "github_pr_review"]),
        },
        ExpectedConfig {
            file: "gallery/18-gitlab-workflow.conf",
            disposition: Disposition::Standalone(&["gitlab", "gitlab_mr_review"]),
        },
        ExpectedConfig {
            file: "gallery/19-monthly-report.conf",
            disposition: Disposition::Standalone(&["monthly", "monthly"]),
        },
        ExpectedConfig {
            file: "gallery/20-self-update.conf",
            disposition: Disposition::Standalone(&["interval", "fswatch"]),
        },
        ExpectedConfig {
            file: "gallery/21-webhook-doorbell.conf",
            disposition: Disposition::Standalone(&["webhook"]),
        },
        ExpectedConfig {
            file: "gallery/22-on-demand.conf",
            disposition: Disposition::Standalone(&["none"]),
        },
        ExpectedConfig {
            file: "gallery/23-service-control.conf",
            disposition: Disposition::Standalone(&["none", "interval", "interval"]),
        },
        ExpectedConfig {
            file: "gallery/24-constants.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/25-service-instances.conf",
            disposition: Disposition::Standalone(&["interval", "interval", "interval"]),
        },
        ExpectedConfig {
            file: "gallery/26-file-guards.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/27-config-reload.conf",
            disposition: Disposition::Standalone(&["fswatch"]),
        },
    ];

    /// The `examples/` root, anchored at the crate so the walk is hermetic — the
    /// same anchor the example tests have always used.
    const EXAMPLES_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");

    /// Collect every `.conf` under `examples/` and `examples/gallery/` as paths
    /// relative to the examples root (e.g. `"afkd.conf"`,
    /// `"gallery/02-interval-job.conf"`). Two explicit dirs, not a deep recursive
    /// walker: the gallery is the only subdir today, and a new subdir is itself a
    /// structural change worth a deliberate test edit. Non-`.conf` files (today
    /// `README.md`) are filtered out by extension, so they are never treated as
    /// configs.
    fn discover_shipped_configs() -> std::collections::BTreeSet<String> {
        fn conf_files(dir: &Path, prefix: &str, out: &mut std::collections::BTreeSet<String>) {
            for entry in std::fs::read_dir(dir).expect("examples dir is readable") {
                let path = entry.expect("dir entry").path();
                if path.extension().and_then(|e| e.to_str()) == Some("conf") {
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .expect("utf-8 name");
                    out.insert(format!("{prefix}{name}"));
                }
            }
        }
        let root = Path::new(EXAMPLES_ROOT);
        let mut found = std::collections::BTreeSet::new();
        conf_files(root, "", &mut found);
        conf_files(&root.join("gallery"), "gallery/", &mut found);
        found
    }

    /// Count the leaf **action** steps reachable from `steps` for one fire:
    /// descend every nested body (`repeat`/`if`/`in_worktree`/`in_env`/
    /// `in_parallel`/`in_sandbox`) and follow each `run_workflow` target once
    /// (guarded by `seen_workflows`, so a workflow cycle terminates), tallying
    /// every action leaf — `run_agent`/`run_workflow`/`run_cmd`/`path_exists`/
    /// `is_file`/`is_dir`/`delete_file`/`delete_dir`/`create_dir`/`sleep`/`break`. Mirrors
    /// [`collect_reachable_refs`]' shape; the contract test asserts this is `> 0`
    /// for every shipped service, making "non-empty reachable step set" an
    /// explicit, structural guarantee rather than an incidental one. The
    /// exhaustive `match` (no `_` arm) makes a newly added `Step` variant a
    /// compile error here, so the walk cannot silently miss a new step shape.
    fn count_reachable_action_steps<'a>(
        steps: &'a [Step],
        config: &'a Config,
        seen_workflows: &mut Vec<&'a str>,
    ) -> usize {
        let mut count = 0;
        for step in steps {
            match step {
                Step::RunAgent { .. }
                | Step::RunCmd { .. }
                | Step::PathExists { .. }
                | Step::IsFile { .. }
                | Step::IsDir { .. }
                | Step::DeleteFile { .. }
                | Step::DeleteDir { .. }
                | Step::CreateDir { .. }
                | Step::Sleep { .. }
                | Step::Break { .. }
                // `afkd_quit` is a terminal action leaf: `afkd_selfrestart`'s
                // body is this step alone, and it must count as a non-empty action set
                // (ADR-0049).
                | Step::AfkdQuit { .. }
                // `afkd_reload` is a terminal action leaf too: a service whose only body
                // step reloads the config still has a non-empty action set (ADR-0028).
                | Step::AfkdReload { .. }
                // A per-service lifecycle verb is a terminal action leaf too: a service
                // whose only body step is `afkd_stop self` has a non-empty action set
                // (ADR-0052).
                | Step::AfkdLifecycle { .. }
                // `fail` is a terminal action leaf: a service whose only reachable
                // step is a `fail` still has a non-empty action set (ADR-0039).
                | Step::Fail { .. } => count += 1,
                Step::RunWorkflow { name } => {
                    count += 1;
                    if !seen_workflows.contains(&name.as_str()) {
                        seen_workflows.push(name);
                        if let Some(wf) = config.workflows.iter().find(|w| &w.name == name) {
                            count +=
                                count_reachable_action_steps(&wf.steps, config, seen_workflows);
                        }
                    }
                }
                Step::If {
                    body, else_body, ..
                } => {
                    count += count_reachable_action_steps(body, config, seen_workflows);
                    count += count_reachable_action_steps(else_body, config, seen_workflows);
                }
                Step::InSandbox { body, .. }
                | Step::Repeat { body, .. }
                | Step::InWorktree { body, .. }
                | Step::InEnv { body, .. }
                | Step::InParallel { body }
                // Dead post-expansion (a lowered `Config` holds no `foreach`); recurse
                // the body for totality.
                | Step::ForEach { body, .. } => {
                    count += count_reachable_action_steps(body, config, seen_workflows);
                }
            }
        }
        count
    }

    #[test]
    fn every_shipped_example_config_is_a_tested_contract() {
        // One authoritative, data-driven guard over EVERY config we ship under
        // `examples/`. It subsumes the former per-file example/gallery validation
        // tests (afkd.conf, the lifecycle gallery, the gitea gallery) by asserting
        // a strict superset for those files — load + validate + per-service trigger
        // kind — without leaving duplicated, drifting assertions. Hermetic: it only
        // reads in-repo files via CARGO_MANIFEST_DIR and constructs/drops config
        // models; `load`/`validate` do no network, no spawn, no `~/.afkd`, no
        // filesystem mutation.

        // (1) Total coverage: the directory and the manifest must name the SAME
        // set of `.conf` files. A new config slipped in untested, or a renamed /
        // deleted one, fails here with the symmetric difference — the documented
        // data-driven mechanism, and the reason adding an example costs one
        // manifest line.
        let on_disk = discover_shipped_configs();
        let in_manifest: std::collections::BTreeSet<String> = SHIPPED_EXAMPLES
            .iter()
            .map(|e| e.file.to_string())
            .collect();
        let unlisted: Vec<&String> = on_disk.difference(&in_manifest).collect();
        let missing: Vec<&String> = in_manifest.difference(&on_disk).collect();
        assert!(
            unlisted.is_empty() && missing.is_empty(),
            "examples/ and SHIPPED_EXAMPLES disagree.\n  \
             on disk but not in the manifest (a new config slipped in untested): {unlisted:?}\n  \
             in the manifest but not on disk (a renamed/deleted config): {missing:?}"
        );

        // (2) Per-file contract, dispatched on disposition.
        for entry in SHIPPED_EXAMPLES {
            let path = format!("{EXAMPLES_ROOT}/{}", entry.file);
            match &entry.disposition {
                Disposition::Standalone(expected_kinds) => {
                    // (2a) Loads + validates through the binary's load → build_services
                    // path (minus the supervisor). `validate` Ok IS the no-dangling-
                    // reference guarantee — undefined run_workflow/run_agent/in_sandbox
                    // names are rejected at load time.
                    let config =
                        load(&path).unwrap_or_else(|e| panic!("{} parses: {e:?}", entry.file));
                    validate(&path).unwrap_or_else(|e| panic!("{} validates: {e:?}", entry.file));

                    // (2b) Trigger kind per service, in declaration order. An
                    // `interval` silently parsed as `fswatch`, or a dropped/extra
                    // service, fails here.
                    let kinds: Vec<String> =
                        service_plan(&config).map(|d| d.trigger_kind).collect();
                    assert_eq!(
                        kinds, *expected_kinds,
                        "{} trigger kinds differ",
                        entry.file
                    );

                    // (2c) Non-empty reachable per-fire step set for every service.
                    // The "no dangling references" half is carried by (2a); this is
                    // the "non-empty" half.
                    for service in &config.services {
                        let mut seen = Vec::new();
                        let reachable =
                            count_reachable_action_steps(&service.on_trigger, &config, &mut seen);
                        assert!(
                            reachable > 0,
                            "{} service `{}` has an empty reachable step set",
                            entry.file,
                            service.name
                        );
                    }
                }
                Disposition::Fragment { included_by } => {
                    // Loads / parses.
                    let frag =
                        load(&path).unwrap_or_else(|e| panic!("{} parses: {e:?}", entry.file));
                    // Is genuinely a fragment — confirms the classification rather
                    // than trusting the manifest label, and documents why the
                    // standalone per-service assertions are skipped.
                    assert!(
                        frag.services.is_empty(),
                        "{} is labelled a fragment but declares services",
                        entry.file
                    );
                    // Reachable via its including config: `include`ing it actually
                    // splices the fragment in (the includer's full validation is
                    // covered by its own standalone arm). Read the agent names from
                    // the fragment itself, so nothing is hardcoded.
                    let includer_path = format!("{EXAMPLES_ROOT}/{included_by}");
                    let includer = load(&includer_path)
                        .unwrap_or_else(|e| panic!("{included_by} parses: {e:?}"));
                    for agent in &frag.agents {
                        assert!(
                            includer.agents.iter().any(|a| a.name == agent.name),
                            "{included_by} does not include fragment agent `{}` from {}",
                            agent.name,
                            entry.file
                        );
                    }
                }
                Disposition::Reference => {
                    // A full reference dump: loads + validates clean and declares no
                    // service (it exists to be read/copied, not run). `keys.conf` is
                    // the first — its keymap-equals-default guarantee is a dedicated
                    // test (`shipped_keys_conf_lowers_to_the_default_keymap`).
                    let config =
                        load(&path).unwrap_or_else(|e| panic!("{} parses: {e:?}", entry.file));
                    validate(&path).unwrap_or_else(|e| panic!("{} validates: {e:?}", entry.file));
                    assert!(
                        config.services.is_empty(),
                        "{} is a reference dump but declares services",
                        entry.file
                    );
                }
            }
        }
    }

    #[test]
    fn shipped_keys_conf_lowers_to_the_default_keymap() {
        // The shipped `examples/keys.conf` documents every action AT ITS DEFAULT, so
        // lowering it must yield a keymap byte-for-byte equal to the stock default —
        // proving the reference file carries no drift from the built-in table
        // (keybindings slice 1). A drifted binding (or a dropped/added action line)
        // reds here.
        let path = format!("{EXAMPLES_ROOT}/keys.conf");
        let config = load(&path).expect("keys.conf parses");
        assert_eq!(config.keymap, afkd_config::Keymap::default());
    }

    #[test]
    fn default_config_template_parses_and_validates() {
        // The embedded `assets/default-config.conf` is the commented template
        // afkd seeds into ~/.afkd/afkd.conf on first run (ADR-0020 §5). Its
        // one ACTIVE service is the harmless `welcome` echo; the rest is a
        // commented walkthrough. This guard proves the active config parses AND
        // validates structurally through the SAME load + build_services path the
        // binary wires at `run` (mirroring the shipped-example guards above).
        // Hermetic: no network, no spawn. If the DSL ever changes, this keeps the
        // template honest.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/default-config.conf");
        let config = load(path).expect("the embedded config template parses");
        let process_groups = ChildProcessGroups::new();
        build_services(
            &config,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("the embedded config template constructs");
        validate(path).expect("the embedded config template validates through the public wrapper");
    }

    #[test]
    fn default_config_template_runs_only_the_welcome_service() {
        // Friendly-first-run invariant (the whole point of the reshaped template):
        // a fresh `afkd run` must do ONLY the harmless `welcome` echo — every
        // realistic example is commented out, so it cannot run by default and
        // produce the old placeholder failures (mkdir/watch-arm/rm). Enumerate the
        // ACTIVE services via the same load + build_services path `run` uses and
        // assert it is exactly one service named `welcome`.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/default-config.conf");
        let config = load(path).expect("the embedded config template parses");
        let names: Vec<&str> = config.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["welcome"],
            "the active config must run exactly the welcome service, got {names:?}"
        );
        let process_groups = ChildProcessGroups::new();
        let services = build_services(
            &config,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("the welcome service constructs");
        assert_eq!(
            services.len(),
            1,
            "exactly one supervised service builds from the active config"
        );
    }

    #[test]
    fn default_config_template_has_no_replace_me_in_active_config() {
        // Locks in "the active config needs zero edits": every REPLACE_ME / placeholder
        // spelling must live ONLY on a commented line, never in active config. Read the
        // embedded asset and assert no non-comment (trimmed start not `#`) line contains
        // `REPLACE_ME`.
        const TEMPLATE: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/default-config.conf"
        ));
        for (i, line) in TEMPLATE.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with('#') {
                continue;
            }
            assert!(
                !line.contains("REPLACE_ME"),
                "active (non-comment) line {} contains REPLACE_ME: {line:?}",
                i + 1
            );
        }
    }

    #[test]
    fn default_config_template_has_no_em_dash() {
        // The scaffolded template is written to the user's disk at bootstrap, so its
        // prose (comments + the active `welcome` echo) is text afkd emits. Lock in the
        // UI-string sweep: no U+2014 anywhere in the embedded template.
        assert!(
            !CONFIG_TEMPLATE.contains('\u{2014}'),
            "the scaffolded config template must use plain hyphens, not em dashes"
        );
    }

    #[test]
    fn validate_rejects_an_unknown_trigger_kind() {
        // Wire-time (not just load-time): an unknown trigger kind is caught by
        // `build_services`, exactly what `run` would catch at start-up.
        let dir = std::env::temp_dir().join(format!("afkd-validate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("bad-trigger.conf");
        std::fs::write(&path, "service s { trigger bogus { } }").expect("write config");
        let err = validate(&path).expect_err("an unknown trigger kind must fail validation");
        assert!(
            matches!(err, ConfigError::UnknownKind { ref role, .. } if role == "trigger"),
            "{err:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn validate_rejects_a_missing_trigger_at_load() {
        // Load-time layer: a service with no trigger fails in `afkd-config`'s
        // `validate`, before construction — `validate` surfaces it the same way.
        let dir = std::env::temp_dir().join(format!("afkd-validate-mt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("no-trigger.conf");
        std::fs::write(&path, r#"service s { run { run_cmd "true" } }"#).expect("write config");
        let err = validate(&path).expect_err("a service with no trigger must fail validation");
        assert!(
            matches!(err, ConfigError::ServiceWithoutTrigger { ref name, .. } if name == "s"),
            "expected a load-time ServiceWithoutTrigger fault, got {err:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn validate_accepts_a_jittered_every_and_rejects_a_bad_range() {
        // A `2m..3m` range on `every` validates (it is sampled per cycle at run
        // time, never at validate); an inverted/equal range is caught wire-time by
        // the interval factory as an `InvalidSetting` naming the key.
        let dir = std::env::temp_dir().join(format!("afkd-validate-jit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");

        let good = dir.join("jitter-ok.conf");
        std::fs::write(
            &good,
            r#"
            service s {
              work_dir "/repo"
              trigger interval { every "2m..3m" }
              run { run_cmd "true" }
            }
            "#,
        )
        .expect("write config");
        validate(&good).expect("a jittered `every` range validates");

        let bad = dir.join("jitter-bad.conf");
        std::fs::write(
            &bad,
            r#"
            service s {
              work_dir "/repo"
              trigger interval { every "2m..2m" }
              run { run_cmd "true" }
            }
            "#,
        )
        .expect("write config");
        let err = validate(&bad).expect_err("an equal-bounds range must fail validation");
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref key, .. } if key == "every"),
            "{err:?}"
        );

        let _ = std::fs::remove_file(&good);
        let _ = std::fs::remove_file(&bad);
    }

    #[test]
    fn validate_report_carries_an_unknown_model_warning_stamped_with_the_path() {
        // A clean config whose only
        // wrinkle is an unrecognized `model` produces ZERO errors and exactly one
        // `UnknownModel` warning in `report.warnings`, its `file` stamped with the root
        // config path (the vendor crate left it empty) so it renders a usable location.
        let dir = std::env::temp_dir().join(format!("afkd-validate-model-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("unknown-model.conf");
        std::fs::write(
            &path,
            r#"
            agent bot { worker claude { model fable } }
            service s {
              work_dir "/repo"
              trigger interval { }
              run { run_agent bot { prompt "x" } }
            }
            "#,
        )
        .expect("write config");
        let report = validate_report(&path);
        assert!(
            report.errors.is_empty(),
            "warning-only: {:?}",
            report.errors
        );
        let model_warnings: Vec<_> = report
            .warnings
            .iter()
            .filter(|w| matches!(w, ConfigWarning::UnknownModel { .. }))
            .collect();
        assert_eq!(model_warnings.len(), 1, "exactly one unknown-model warning");
        let ConfigWarning::UnknownModel {
            agent,
            model,
            suggestion,
            file,
            ..
        } = model_warnings[0]
        else {
            unreachable!("filtered to UnknownModel");
        };
        assert_eq!(agent, "bot");
        assert_eq!(model, "fable");
        assert_eq!(suggestion.as_deref(), Some("claude-fable-5"));
        assert_eq!(file, &path, "the wiring seam stamped the root config path");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn validate_report_flags_a_removed_sparkline_style_directive() {
        // `afkd validate` runs the *collecting* parser (`load_collecting`), so the
        // removed `sparkline_style` directive must surface as a stamped `RemovedDirective`
        // finding on that path (not just the first-fault `load` run-path). The config is
        // otherwise error-free so the removal is what surfaces (validate-first-error-masks-
        // settings), and the finding stamps `path:line` with the delete-the-line fix.
        let dir = std::env::temp_dir().join(format!("afkd-validate-spark-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("removed-spark.conf");
        std::fs::write(
            &path,
            "sparkline_style block\n\
             service s {\n\
               work_dir \"/repo\"\n\
               trigger interval { }\n\
               run { run_cmd \"true\" }\n\
             }\n",
        )
        .expect("write config");
        let report = validate_report(&path);
        let removed: Vec<_> = report
            .errors
            .iter()
            .filter(|f| matches!(f.error, ConfigError::RemovedDirective { .. }))
            .collect();
        assert_eq!(
            removed.len(),
            1,
            "the collecting validate surfaces exactly one RemovedDirective: {:?}",
            report.errors
        );
        let finding = removed[0];
        let ConfigError::RemovedDirective { word, line } = &finding.error else {
            unreachable!("filtered to RemovedDirective");
        };
        assert_eq!(word, "sparkline_style");
        assert_eq!(*line, 1, "stamped on the directive's own line");
        assert_eq!(
            finding.location(),
            format!("{}:1", path.display()),
            "validate stamps the finding with path:line"
        );
        assert_eq!(finding.fix_note(), "remove the line");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn validate_report_collects_a_worker_router_failure() {
        // A base agent whose worker setting the provider rejects (`effort ludicrous`) lowers
        // cleanly at the config layer but fails the shared worker-router build in the wiring
        // pass; `validate_report` collects that `Err` as an `InvalidSetting` finding instead
        // of letting a bad worker reach a live run.
        let dir = std::env::temp_dir().join(format!("afkd-validate-worker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("bad-worker.conf");
        std::fs::write(
            &path,
            r#"
            agent bot { worker claude { effort ludicrous } }
            service s {
              work_dir "/repo"
              trigger interval { }
              run { run_agent bot { prompt "x" } }
            }
            "#,
        )
        .expect("write config");
        let report = validate_report(&path);
        let flagged = report.errors.iter().any(
            |f| matches!(&f.error, ConfigError::InvalidSetting { key, .. } if key == "effort"),
        );
        assert!(flagged, "an invalid worker setting is a wiring finding");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn validate_report_rejects_run_thread_under_a_keyless_trigger() {
        // ADR-0067 keyless-gate: `@{run:thread}` in a worker setting of an agent a
        // keyless service runs is a hard `path:line` fault — a claim-less trigger has no
        // claimed unit, so there is no thread to name. The fixture is otherwise
        // error-free so the wiring pass is reached (`validate-first-error-masks-settings`).
        let dir = std::env::temp_dir().join(format!("afkd-validate-thread-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("keyless-thread.conf");
        std::fs::write(
            &path,
            r#"
            agent bot { worker claude { model "@{run:thread}" } }
            service s {
              work_dir "/repo"
              trigger interval { }
              run { run_agent bot { prompt "x" } }
            }
            "#,
        )
        .expect("write config");
        let report = validate_report(&path);
        let thread_findings: Vec<_> = report
            .errors
            .iter()
            .filter(|f| match &f.error {
                ConfigError::InvalidSetting { problem, .. } => problem.contains("@{run:thread}"),
                _ => false,
            })
            .collect();
        assert_eq!(
            thread_findings.len(),
            1,
            "one thread finding: {:?}",
            report.errors
        );
        let ConfigError::InvalidSetting {
            kind, key, line, ..
        } = &thread_findings[0].error
        else {
            unreachable!("filtered to InvalidSetting");
        };
        assert_eq!(kind, "claude", "the error names the worker kind");
        assert_eq!(key, "model");
        // The `path:line` points at the offending `model` line (line 2 of the source).
        assert_eq!(*line, 2, "the finding's line is the `model` line");
        if let ConfigError::InvalidSetting { problem, .. } = &thread_findings[0].error {
            assert!(
                problem.contains("interval"),
                "names the trigger kind: {problem}"
            );
        }
        assert_eq!(thread_findings[0].file, path, "stamped with the root path");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn validate_report_rejects_run_thread_in_a_session_key_under_a_keyless_trigger() {
        let dir = std::env::temp_dir().join(format!(
            "afkd-validate-session-thread-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("keyless-session.conf");
        std::fs::write(
            &path,
            r#"
            agent bot { worker claude { session "@{run:thread}" } }
            service s {
              work_dir "/repo"
              trigger interval { }
              run { run_agent bot { prompt "x" } }
            }
            "#,
        )
        .expect("write config");
        let report = validate_report(&path);
        let thread_findings: Vec<_> = report
            .errors
            .iter()
            .filter(|f| match &f.error {
                ConfigError::InvalidSetting { problem, .. } => problem.contains("@{run:thread}"),
                _ => false,
            })
            .collect();
        assert_eq!(
            thread_findings.len(),
            1,
            "one thread finding on the session key: {:?}",
            report.errors
        );
        let ConfigError::InvalidSetting { kind, key, .. } = &thread_findings[0].error else {
            unreachable!("filtered to InvalidSetting");
        };
        assert_eq!(kind, "claude", "the error names the worker kind");
        assert_eq!(key, "session", "the finding points at the session key");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn validate_report_allows_run_thread_under_a_claiming_trigger() {
        // The gate is trigger-scoped, not a blanket ban: the same `@{run:thread}` under a
        // `trello` service (which claims a unit, so `provides_thread == true`) raises NO
        // thread finding. Dummy board/key/token so the trigger builds cleanly.
        let dir =
            std::env::temp_dir().join(format!("afkd-validate-thread-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("claiming-thread.conf");
        std::fs::write(
            &path,
            r#"
            agent bot { worker claude { model "@{run:thread}" } }
            service s {
              work_dir "/repo"
              trigger trello {
                board "https://trello.com/b/X/y"
                api_key "k"
                token "t"
              }
              run { run_agent bot { prompt "x" } }
            }
            "#,
        )
        .expect("write config");
        let report = validate_report(&path);
        let thread_findings = report.errors.iter().any(|f| match &f.error {
            ConfigError::InvalidSetting { problem, .. } => problem.contains("@{run:thread}"),
            _ => false,
        });
        assert!(
            !thread_findings,
            "a claiming trigger legalizes @{{run:thread}}: {:?}",
            report.errors
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn build_services_wires_a_monthly_trigger() {
        // The real construction path: a `monthly` trigger (mixed numerics + `last`)
        // validates cleanly through `build_services` — no error, no warning (day 1/15
        // do not overshoot).
        let dir =
            std::env::temp_dir().join(format!("afkd-validate-monthly-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("monthly.conf");
        std::fs::write(
            &path,
            r#"
            service s {
              work_dir "/repo"
              trigger monthly { day 1 15 last; at "09:00"; timezone "Europe/Amsterdam" }
              run { run_cmd "true" }
            }
            "#,
        )
        .expect("write config");
        let report = validate_report(&path);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(
            !report
                .warnings
                .iter()
                .any(|w| matches!(w, ConfigWarning::MonthlyDayOvershoot { .. })),
            "day 1/15/last does not overshoot"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn validate_report_carries_a_monthly_overshoot_warning_stamped_with_the_path() {
        let dir = std::env::temp_dir().join(format!("afkd-validate-over-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("overshoot.conf");
        std::fs::write(
            &path,
            r#"
            service month_end {
              work_dir "/repo"
              trigger monthly { day 31; at "09:00" }
              run { run_cmd "true" }
            }
            "#,
        )
        .expect("write config");
        let report = validate_report(&path);
        assert!(
            report.errors.is_empty(),
            "warning-only: {:?}",
            report.errors
        );
        let overshoots: Vec<_> = report
            .warnings
            .iter()
            .filter(|w| matches!(w, ConfigWarning::MonthlyDayOvershoot { .. }))
            .collect();
        assert_eq!(overshoots.len(), 1, "exactly one overshoot warning");
        let ConfigWarning::MonthlyDayOvershoot {
            service,
            days,
            file,
            ..
        } = overshoots[0]
        else {
            unreachable!("filtered to MonthlyDayOvershoot");
        };
        assert_eq!(service, "month_end");
        assert_eq!(days, &vec![31]);
        assert_eq!(file, &path, "the wiring seam stamped the root config path");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn validate_rejects_a_bad_sandbox_key() {
        // Wire-time hermetic sandbox check: a malformed sandbox policy (the
        // removed `enforcement` key) fails in `build_services` with no spawn.
        let dir = std::env::temp_dir().join(format!("afkd-validate-sb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("bad-sandbox.conf");
        std::fs::write(
            &path,
            r#"
            sandbox bad { network none; enforcement required }
            service s {
              work_dir "/repo"
              trigger interval { }
              run { in_sandbox bad { run_cmd "true" } }
            }
            "#,
        )
        .expect("write config");
        let err = validate(&path).expect_err("a bad sandbox key must fail validation");
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "sandbox"),
            "{err:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    fn load_src(src: &str) -> Config {
        let loader = MemoryLoader::new().with("afkd.conf", src);
        ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load()
            .unwrap()
    }

    /// ADR-0052: a per-service lifecycle verb is a terminal action leaf, so a service
    /// whose whole body is `afkd_stop self` has a **non-empty** reachable action set —
    /// the guarantee the shipped-corpus contract asserts over every service.
    #[test]
    fn a_lifecycle_verb_counts_as_a_reachable_action() {
        let config = load_src("service parker {\n  trigger none\n  run { afkd_stop self }\n}\n");
        let mut seen = Vec::new();
        assert_eq!(
            count_reachable_action_steps(&config.services[0].on_trigger, &config, &mut seen),
            1,
        );
    }

    /// ADR-0050 §2/§6b: with **no** `runs_dir` directive, [`runs_base`] anchors
    /// on the afkd `home`'s `.afkd/runs`, so a service resolves to
    /// `<home>/.afkd/runs/<service>` — the central default, not the service `work_dir`.
    /// Pure over an explicit `home`, so no env is touched.
    #[test]
    fn runs_base_defaults_to_home_dot_afkd_runs() {
        let config = load_src("service alpha {\n  work_dir \"/srv/shared\"\n  trigger none\n  run { run_cmd \"true\" }\n}\n");
        let home = std::path::Path::new("/home/u");
        let base = runs_base(&config, Some(home), &config.services[0].root);
        assert_eq!(
            base.join(&config.services[0].name),
            std::path::Path::new("/home/u/.afkd/runs/alpha")
        );
    }

    /// With no `runs_dir` **and** no home anchor (an explicit `[PATH]`
    /// config with `$HOME`/`$AFKD_HOME` unset), [`runs_base`] falls back to the legacy
    /// `service_root/.afkd/runs` so runs stay functional.
    #[test]
    fn runs_base_falls_back_to_service_root_without_home() {
        let config = load_src("service alpha {\n  work_dir \"/srv/shared\"\n  trigger none\n  run { run_cmd \"true\" }\n}\n");
        let base = runs_base(&config, None, &config.services[0].root);
        assert_eq!(base, std::path::Path::new("/srv/shared/.afkd/runs"));
    }

    /// ADR-0050 §2/§6b: a `runs_dir "<path>"` directive relocates **every**
    /// service's run tree wholesale under `<path>` (the value used verbatim, no
    /// `.afkd/runs` leaf), and two services sharing a `work_dir` get **distinct**
    /// `<path>/<service>/` parents — the structural cross-service isolation that keeps
    /// them from colliding on an identical run name. The explicit base beats the home
    /// anchor, so the passed `home` is irrelevant.
    #[test]
    fn runs_dir_relocates_every_service_and_stays_per_service() {
        let config = load_src(
            "runs_dir \"/central\"\n\
             service alpha {\n  work_dir \"/srv/shared\"\n  trigger interval { every 1s }\n  run { run_cmd \"true\" }\n}\n\
             service beta {\n  work_dir \"/srv/shared\"\n  trigger interval { every 1s }\n  run { run_cmd \"true\" }\n}\n",
        );
        let home = std::path::Path::new("/home/ignored");
        let alpha = &config.services[0];
        let beta = &config.services[1];
        // Composed through the same seam the writer (`scratch_root`) uses, so the mirror
        // cannot drift from it.
        assert_eq!(
            runs_base(&config, Some(home), &alpha.root).join(name_segment(&alpha.name)),
            std::path::Path::new("/central/alpha")
        );
        assert_eq!(
            runs_base(&config, Some(home), &beta.root).join(name_segment(&beta.name)),
            std::path::Path::new("/central/beta")
        );
        // Same base, distinct per-service parents (§6b structural isolation).
        assert_ne!(
            runs_base(&config, Some(home), &alpha.root).join(name_segment(&alpha.name)),
            runs_base(&config, Some(home), &beta.root).join(name_segment(&beta.name))
        );
    }

    #[test]
    fn scratch_root_encodes_a_namespaced_service_segment() {
        // The writer's composition for an n-segment namespaced service
        // lands on the literal encoded dir, not a `::` one. Hard-coded expectation (not
        // re-derived through the seam), so it cannot be tautological.
        let config = load_src(
            "runs_dir \"/central\"\n\
             service a::b::c {\n  trigger interval { every 1s }\n  run { run_cmd \"true\" }\n}\n",
        );
        let svc = &config.services[0];
        assert_eq!(svc.name, "a::b::c", "identity keeps the `::` spelling");
        let home = std::path::Path::new("/home/ignored");
        assert_eq!(
            runs_base(&config, Some(home), &svc.root).join(name_segment(&svc.name)),
            std::path::Path::new("/central/a__b__c")
        );
    }

    /// A `persist_runs false` service's **live** scratch anchors on the OS temp dir —
    /// `<temp>/afkd/runs/<service>`, the pre-ADR-0050 anchor — with the same `name_segment`
    /// encoding the persistent side uses. Hard-coded expectations, not re-derived through
    /// the seams.
    #[test]
    fn ephemeral_scratch_root_anchors_on_the_temp_dir_beside_an_untouched_runs_dir() {
        let config = load_src(
            "runs_dir \"/central\"\n\
             service a::b::c {\n  persist_runs false\n  trigger interval { every 1s }\n  run { run_cmd \"true\" }\n}\n",
        );
        let svc = &config.services[0];
        assert!(!svc.persist_runs, "the service opted out");
        assert_eq!(
            ephemeral_scratch_root(std::path::Path::new("/ramdisk"), svc),
            std::path::Path::new("/ramdisk/afkd/runs/a__b__c"),
            "the live scratch base is temp-anchored and `runs_dir`-blind",
        );
        assert_eq!(
            scratch_root(&config, svc),
            std::path::Path::new("/central/a__b__c"),
            "and the fault-relocation destination is still the `runs_dir` base",
        );
    }

    #[test]
    fn service_plan_describes_each_service() {
        let cfg = load_src(
            r#"
            service work {
              work_dir "/repo"
              trigger trello { board "https://trello.com/b/X/y" }
              run { run_cmd "a"; run_cmd "b" }
            }
            service tick {
              trigger interval { every 5s }
            }
            "#,
        );
        let plan: Vec<_> = service_plan(&cfg).collect();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].name, "work");
        assert_eq!(plan[0].trigger_kind, "trello");
        assert_eq!(plan[0].working_location, PathBuf::from("/repo"));
        assert_eq!(plan[1].trigger_kind, "interval");
    }

    #[test]
    fn run_with_no_service_refuses() {
        let cfg = load_src(r#"workflow w { run_cmd "true" }"#);
        assert_eq!(plan_run(&cfg), RunPlan::NoService);
    }

    #[test]
    fn run_with_services_describes_them() {
        let cfg = load_src(r#"service s { trigger interval { } }"#);
        match plan_run(&cfg) {
            RunPlan::Describe(lines) => assert_eq!(lines.len(), 1),
            other => panic!("expected describe, got {other:?}"),
        }
    }

    #[test]
    fn outcome_exit_codes() {
        assert_eq!(Outcome::Success.exit_code(), 0);
        assert_eq!(Outcome::Failure.exit_code(), 1);
        assert_eq!(Outcome::Usage.exit_code(), 2);
        assert_eq!(Outcome::NotReady.exit_code(), 3);
        assert_eq!(Outcome::Interrupted.exit_code(), 130);
    }

    #[test]
    fn shutdown_intent_maps_to_outcome() {
        // The `afkd_quit` step drains the daemon and exits through the Graceful →
        // Success (0) path; the process manager owns relaunch.
        assert_eq!(outcome_of(Shutdown::Graceful), Outcome::Success);
        assert_eq!(outcome_of(Shutdown::Forced), Outcome::Interrupted);
    }

    #[test]
    fn instance_lock_is_exclusive_per_home_carries_pid_and_releases_on_drop() {
        // The first acquire holds the per-home lock and stamps its pid; a second in the
        // SAME home refuses with `AlreadyRunning` (carrying the lock path + the running
        // pid); a DIFFERENT home is independent; dropping the first frees it. Uses the
        // env-free `_at` core so the test controls the home without touching `$HOME`.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let home = dir.path().join("home-a");
        let other_home = dir.path().join("home-b");

        let first = acquire_instance_lock_at(&home).expect("first acquires");
        assert_eq!(first.path(), home.join(paths::RUN_LOCK_FILENAME));
        // The lock file carries our pid, and the liveness probe reports it.
        assert_eq!(running_instance_pid_at(&home), Some(std::process::id()));

        match acquire_instance_lock_at(&home) {
            Err(InstanceLockError::AlreadyRunning { path, pid }) => {
                assert_eq!(path, home.join(paths::RUN_LOCK_FILENAME));
                assert_eq!(pid, Some(std::process::id()));
            }
            other => panic!("a second acquire in the same home must refuse: {other:?}"),
        }

        // A different home is independent — it acquires while the first is still held.
        let _other = acquire_instance_lock_at(&other_home).expect("distinct home acquires");

        // Releasing the first frees its lock: the liveness probe now reports no holder,
        // and a fresh acquire succeeds.
        drop(first);
        assert_eq!(running_instance_pid_at(&home), None);
        let _reacquired = acquire_instance_lock_at(&home).expect("re-acquires after release");
    }

    #[test]
    fn trello_add_member_reads_bare_and_quoted_self() {
        // The `self` operand is spelled bare or quoted; a settings value carries no
        // quoting by the time `board_config` reads it, so both parse to the same
        // `SelfMember`. Proven through the REAL grammar — this is the only place in
        // the tree where parsed config text meets `afkd_trello::board_config`; a
        // hand-built `SettingsTree` could not tell the two spellings apart.
        use afkd_trello::{LifecycleAction, MemberRef};
        let cfg = load_src(
            r#"
            service board {
              trigger trello {
                board "https://trello.com/b/X/y"
                api_key "k"
                token "t"
                on_claim { add_member self }
                on_done { add_member "self" }
                on_fail { add_member "marisa" }
              }
              run { run_cmd "a" }
            }
            "#,
        );
        let board = afkd_trello::board_config(&cfg.services[0].trigger.settings).expect("valid");
        let want_self = vec![LifecycleAction::AddMember(MemberRef::SelfMember)];
        assert_eq!(board.on_claim, want_self);
        assert_eq!(board.on_done, want_self);
        assert_eq!(
            board.on_fail,
            vec![LifecycleAction::AddMember(MemberRef::Username(
                "marisa".into()
            ))]
        );
    }

    #[test]
    fn trello_remove_member_reads_bare_and_quoted_self() {
        // The mirror of `add_member`: the `self` operand is spelled bare or quoted and
        // parses to the same `SelfMember`, since the settings value carries no quoting
        // by the time `board_config` reads it. Proven through the REAL grammar — the
        // only place parsed config text meets `afkd_trello::board_config`.
        use afkd_trello::{LifecycleAction, MemberRef};
        let cfg = load_src(
            r#"
            service board {
              trigger trello {
                board "https://trello.com/b/X/y"
                api_key "k"
                token "t"
                on_claim { remove_member self }
                on_done { remove_member "self" }
                on_fail { remove_member "marisa" }
              }
              run { run_cmd "a" }
            }
            "#,
        );
        let board = afkd_trello::board_config(&cfg.services[0].trigger.settings).expect("valid");
        let want_self = vec![LifecycleAction::RemoveMember(MemberRef::SelfMember)];
        assert_eq!(board.on_claim, want_self);
        assert_eq!(board.on_done, want_self);
        assert_eq!(
            board.on_fail,
            vec![LifecycleAction::RemoveMember(MemberRef::Username(
                "marisa".into()
            ))]
        );
    }

    #[test]
    fn trello_require_member_reads_bare_and_quoted_self() {
        // As with `add_member`, the intake gate's `self` operand is spelled bare or
        // quoted and parses to the same `SelfMember` — the settings tree carries no
        // quoting. Proven through the REAL grammar for the same reason: a hand-built
        // `SettingsTree` could not tell the two spellings apart.
        use afkd_trello::MemberRef;
        let gate = |operand: &str| {
            let cfg = load_src(&format!(
                r#"
                service board {{
                  trigger trello {{
                    board "https://trello.com/b/X/y"
                    api_key "k"
                    token "t"
                    require_member {operand}
                  }}
                  run {{ run_cmd "a" }}
                }}
                "#
            ));
            afkd_trello::board_config(&cfg.services[0].trigger.settings)
                .expect("valid")
                .require_member
        };
        assert_eq!(gate("self"), Some(MemberRef::SelfMember));
        assert_eq!(gate("\"self\""), Some(MemberRef::SelfMember));
        assert_eq!(
            gate("\"marisa\""),
            Some(MemberRef::Username("marisa".into()))
        );
    }

    #[test]
    fn trello_require_label_reads_bare_and_quoted_name() {
        // The label intake gate's name is spelled bare or quoted and parses to the
        // same string — the settings tree carries no quoting. Proven through the REAL
        // grammar for the same reason as `require_member`: a hand-built `SettingsTree`
        // could not tell the bare spelling from the quoted one.
        let gate = |operand: &str| {
            let cfg = load_src(&format!(
                r#"
                service board {{
                  trigger trello {{
                    board "https://trello.com/b/X/y"
                    api_key "k"
                    token "t"
                    require_label {operand}
                  }}
                  run {{ run_cmd "a" }}
                }}
                "#
            ));
            afkd_trello::board_config(&cfg.services[0].trigger.settings)
                .expect("valid")
                .require_label
        };
        assert_eq!(gate("Redo"), Some("Redo".to_string()));
        assert_eq!(gate("\"Redo\""), Some("Redo".to_string()));
    }

    #[test]
    fn trello_discuss_with_reads_a_bare_word_and_a_member_list() {
        // The grooming gate's operand shape — the reserved single word `anyone`
        // versus a multi-name allow-list — only differs at the grammar level (one
        // operand is a `Scalar`, several a `List`); a hand-built `SettingsTree` could
        // not tell the two spellings apart. Proven through the REAL grammar, the only
        // place parsed config text meets `afkd_trello::board_config`.
        use afkd_trello::{DiscussWith, MemberRef};
        let gate = |operand: &str| {
            let cfg = load_src(&format!(
                r#"
                service board {{
                  trigger trello {{
                    board "https://trello.com/b/X/y"
                    api_key "k"
                    token "t"
                    discuss_with {operand}
                  }}
                  run {{ run_cmd "a" }}
                }}
                "#
            ));
            afkd_trello::board_config(&cfg.services[0].trigger.settings)
                .expect("valid")
                .discuss_with
        };
        assert_eq!(gate("anyone"), Some(DiscussWith::Anyone));
        assert_eq!(
            gate("alice bob"),
            Some(DiscussWith::Members(vec![
                MemberRef::Username("alice".into()),
                MemberRef::Username("bob".into()),
            ]))
        );
        // `self` stays the reserved operand, even inside the allow-list.
        assert_eq!(
            gate("self"),
            Some(DiscussWith::Members(vec![MemberRef::SelfMember]))
        );
    }

    #[test]
    fn build_services_drives_both_interval_and_trello() {
        let cfg = load_src(
            r#"
            service tick { trigger interval { every 5s } run { run_cmd "true" } }
            service board {
              work_dir "/repo"
              trigger trello {
                board "https://trello.com/b/X/y"
                api_key "k"
                token "t"
                on_claim { move_to "In Progress" }
              }
              run { run_cmd "a" }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let services = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("valid providers");
        // Both kinds are now wired through the same process-groups + supervisor seam.
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].name, "tick");
        assert_eq!(services[1].name, "board");
    }

    #[test]
    fn service_sandbox_property_wraps_lifecycle_bodies_outermost() {
        // The `sandbox NAME` property desugars, at construction, to an OUTERMOST
        // `in_sandbox NAME` around init/run/cleanup alike (ADR-0015 §2). Proven on the
        // built `SupervisedService` so the wiring seam — not just the helper — is
        // exercised: init/cleanup are each wrapped, an inner `in_sandbox` in a body
        // ends up NESTED inside the service scope (the meet's outer-narrows-inner
        // order), and a sibling service without the property is left unwrapped
        //. The `run`/`on_trigger` body wraps identically (same helper) and is
        // exercised behaviourally by the gated live-confinement e2e.
        let cfg = load_src(
            r#"
            sandbox locked { network none }
            sandbox inner  { network none }
            service confined {
              trigger interval { every 5s }
              sandbox locked
              init { in_sandbox inner { run_cmd "i" } }
              run { run_cmd "r" }
              cleanup { run_cmd "c" }
            }
            service plain {
              trigger interval { every 5s }
              init { run_cmd "i" }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let services = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("constructs");

        let confined = services.iter().find(|s| s.name == "confined").unwrap();
        // init: one outermost `in_sandbox locked`, the original inner `in_sandbox`
        // nested inside it (so the meet composes service-outer with body-inner).
        match confined.init.as_slice() {
            [Step::InSandbox { name, body }] => {
                assert_eq!(name, "locked");
                assert!(
                    matches!(body.as_slice(), [Step::InSandbox { name, .. }] if name == "inner"),
                    "inner in_sandbox should nest inside the service scope: {body:?}"
                );
            }
            other => panic!("init not wrapped outermost: {other:?}"),
        }
        // cleanup is wrapped the same way.
        assert!(matches!(
            confined.cleanup.as_slice(),
            [Step::InSandbox { name, .. }] if name == "locked"
        ));

        // A sibling service with no `sandbox` property is byte-for-byte untouched.
        let plain = services.iter().find(|s| s.name == "plain").unwrap();
        assert!(matches!(plain.init.as_slice(), [Step::RunCmd { .. }]));
    }

    #[test]
    fn build_services_drives_both_gitea_kinds() {
        // A config naming each Gitea kind validates and builds a service, the same
        // way interval/trello do — proving both factories are registered and wired
        // through the shared process-groups + supervisor seam (ADR-0031 AC#8).
        let cfg = load_src(
            r#"
            service issues {
              work_dir "/repo"
              trigger gitea {
                base_url "https://gitea.example.com"
                repo "acme/widgets"
                token "PAT"
                source_label "afkd/ready"
                on_claim { assign_me; label_add "afkd/claimed" }
                on_done { close }
              }
              run { run_cmd "a" }
            }
            service reviews {
              work_dir "/repo"
              trigger gitea_pr_review {
                base_url "https://gitea.example.com"
                repo "acme/widgets"
                token "PAT"
                author_me
                on_fail { label_remove "afkd/claimed"; unassign }
              }
              run { run_cmd "a" }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let services = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("valid providers");
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].name, "issues");
        assert_eq!(services[1].name, "reviews");
    }

    #[test]
    fn unknown_gitea_setting_is_invalid_setting_tagged_with_the_kind() {
        // A bad setting under each Gitea kind is a load-time InvalidSetting tagged
        // with that kind — the same provider-validation path interval/trello take.
        let issue = load_src(
            r#"service s { work_dir "/r"; trigger gitea { repo "a/b" bogus "x" } run { run_cmd "t" } }"#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(
            &issue,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("expected a bad gitea setting to fail validation");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "gitea"),
            "got {err:?}"
        );
        // `source_label` is an issue-only key: under the PR-review kind it is an
        // unknown setting, tagged with that kind.
        let pr = load_src(
            r#"service s { work_dir "/r"; trigger gitea_pr_review { repo "a/b" source_label "x" } run { run_cmd "t" } }"#,
        );
        let Err(err) = build_services(
            &pr,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("expected source_label to be rejected under gitea_pr_review");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "gitea_pr_review"),
            "got {err:?}"
        );
    }

    #[test]
    fn both_gitea_kinds_are_registered_trigger_kinds() {
        // Both kinds appear in the registry's candidate set (so the "did you mean…?"
        // hint and kind resolution see them).
        let kinds = ProviderRegistry::builtin().trigger_kinds();
        assert!(kinds.contains(&"gitea"), "gitea kind registered: {kinds:?}");
        assert!(
            kinds.contains(&"gitea_pr_review"),
            "gitea_pr_review kind registered: {kinds:?}"
        );
    }

    #[test]
    fn the_four_new_kinds_are_registered_trigger_kinds() {
        // The two GitLab + two GitHub kinds all appear in the registry's candidate
        // set (ADR-0041), alongside gitea's (parallel to the gitea assertion above).
        let kinds = ProviderRegistry::builtin().trigger_kinds();
        for kind in ["gitlab", "gitlab_mr_review", "github", "github_pr_review"] {
            assert!(kinds.contains(&kind), "{kind} kind registered: {kinds:?}");
        }
    }

    #[test]
    fn build_services_drives_the_gitlab_kinds() {
        // A config naming each GitLab kind validates and builds a service, proving
        // both factories are registered and wired through the shared seam (ADR-0041).
        let cfg = load_src(
            r#"
            service issues {
              work_dir "/repo"
              trigger gitlab {
                base_url "https://gitlab.example.com"
                project "group/widgets"
                token "PAT"
                source_label "afkd::ready"
                on_claim { assign_me; label_add "afkd::claimed" }
                on_done { close }
              }
              run { run_cmd "a" }
            }
            service reviews {
              work_dir "/repo"
              trigger gitlab_mr_review {
                base_url "https://gitlab.example.com"
                project "group/widgets"
                token "PAT"
                author_me
                on_fail { label_remove "afkd::claimed"; unassign }
              }
              run { run_cmd "a" }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let services = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("valid providers");
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].name, "issues");
        assert_eq!(services[1].name, "reviews");
    }

    #[test]
    fn build_services_drives_the_github_kinds() {
        // A config naming each GitHub kind validates and builds a service (ADR-0041).
        let cfg = load_src(
            r#"
            service issues {
              work_dir "/repo"
              trigger github {
                host "github.com"
                repo "acme/widgets"
                token "PAT"
                source_label "afkd/ready"
                on_claim { assign_me; label_add "afkd/claimed" }
                on_done { close }
              }
              run { run_cmd "a" }
            }
            service reviews {
              work_dir "/repo"
              trigger github_pr_review {
                repo "acme/widgets"
                token "PAT"
                author_me
                on_fail { label_remove "afkd/claimed"; unassign }
              }
              run { run_cmd "a" }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let services = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("valid providers");
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].name, "issues");
        assert_eq!(services[1].name, "reviews");
    }

    #[test]
    fn unknown_gitlab_setting_is_invalid_setting_tagged_with_the_kind() {
        // A bad setting under the intake kind is a load-time InvalidSetting tagged
        // with that kind; `source_label` is rejected under the review kind.
        let issue = load_src(
            r#"service s { work_dir "/r"; trigger gitlab { project "g/w" bogus "x" } run { run_cmd "t" } }"#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(
            &issue,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("expected a bad gitlab setting to fail validation");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "gitlab"),
            "got {err:?}"
        );
        let mr = load_src(
            r#"service s { work_dir "/r"; trigger gitlab_mr_review { project "g/w" source_label "x" } run { run_cmd "t" } }"#,
        );
        let Err(err) = build_services(
            &mr,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("expected source_label to be rejected under gitlab_mr_review");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "gitlab_mr_review"),
            "got {err:?}"
        );
    }

    #[test]
    fn unknown_github_setting_is_invalid_setting_tagged_with_the_kind() {
        // A bad setting under the intake kind is a load-time InvalidSetting tagged
        // with that kind; `source_label` is rejected under the review kind.
        let issue = load_src(
            r#"service s { work_dir "/r"; trigger github { repo "a/b" bogus "x" } run { run_cmd "t" } }"#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(
            &issue,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("expected a bad github setting to fail validation");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "github"),
            "got {err:?}"
        );
        let pr = load_src(
            r#"service s { work_dir "/r"; trigger github_pr_review { repo "a/b" source_label "x" } run { run_cmd "t" } }"#,
        );
        let Err(err) = build_services(
            &pr,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("expected source_label to be rejected under github_pr_review");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "github_pr_review"),
            "got {err:?}"
        );
    }

    #[test]
    fn docs_triggers_section_covers_every_registered_kind() {
        // The trigger reference must document exactly the registered kind set: no
        // missing kind (a born-incomplete reference) and no stale or renamed one.
        // Slice the `## Triggers` section and compare its `### \`<kind>\`` headings
        // against the registry's `trigger_kinds()` (the same manifest-relative path
        // reaches the doc as `bootstrap`'s skill-parity test reaches `../../skills`).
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
        // token of every `### ` line (so `### \`gitea\` (issues)` reads as `gitea`).
        let documented: Vec<&str> = section
            .lines()
            .filter_map(|l| l.strip_prefix("### "))
            .filter_map(|l| l.strip_prefix('`'))
            .filter_map(|l| l.split('`').next())
            .collect();

        let kinds = ProviderRegistry::builtin().trigger_kinds();
        for kind in &kinds {
            assert!(
                documented.contains(kind),
                "trigger kind `{kind}` has no `### \\`{kind}\\`` heading in the Triggers \
                 reference; documented: {documented:?}"
            );
        }
        // ...and no heading for a kind the registry does not know (a stale/renamed one).
        for got in &documented {
            assert!(
                kinds.contains(got),
                "Triggers reference has a `### \\`{got}\\`` heading for an unregistered \
                 kind; registered: {kinds:?}"
            );
        }
    }

    #[test]
    fn grammar_covers_the_full_dsl_vocabulary() {
        // The VS Code syntax grammar is a hand-transcribed second copy of the DSL's
        // vocabulary; nothing else in the tree reads it, so a new key can ship without
        // ever touching it and CI stays green (the config just fails to highlight).
        // This guard closes that gap: it diffs the *union* of every authoritative
        // keyword/kind/settings-key table — derived from the parser's own consts, via
        // the `dsl_keywords`/`settings_keys`/`*_kinds` accessors — against the *union*
        // of literal words in the grammar's vocabulary rules, and reds on any drift in
        // either direction. Add a keyword to a parser table without patching the JSON
        // and this goes red; leave a stale/renamed word in the JSON and it goes red too.
        //
        // The union (not per-rule) comparison is deliberate: highlighting is
        // highlighting, so the symptom is "a key fails to colour", which union coverage
        // catches regardless of which rule a word is grouped under — robust to a
        // tmLanguage restructure.

        // Deliberate grammar-only tokens, if any ever become necessary (aim: empty).
        // A future intentional divergence is a one-line, reviewed edit here rather than
        // a silently loosened test.
        const ALLOWLIST: &[&str] = &[];

        let grammar_src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tools/vscode-afkd/syntaxes/afkd.tmLanguage.json"
        ))
        .expect("the VS Code grammar");
        let grammar: serde_json::Value =
            serde_json::from_str(&grammar_src).expect("the grammar is valid JSON");

        // Rules that carry *values* or non-vocabulary syntax, not keys/kinds/keywords:
        // comments, string literals, interpolation namespaces, durations, numbers, and
        // the `true`/`false` constants. Everything else is a vocabulary rule whose
        // parenthesised alternations are keyword literals. This by-name list is the one
        // place the guard couples to the grammar's structure — stable, semantic names.
        const NON_VOCAB_RULES: &[&str] = &[
            "comment",
            "string",
            "triple-string",
            "interpolation",
            "duration",
            "number",
            "constant",
        ];

        // Pull the literal alternatives out of a regex: the contents of each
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
                                    out.insert(alt.to_string());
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

        let repository = grammar["repository"]
            .as_object()
            .expect("the grammar has a repository");
        let mut grammar_words = std::collections::BTreeSet::new();
        for (name, rule) in repository {
            if NON_VOCAB_RULES.contains(&name.as_str()) {
                continue;
            }
            for field in ["match", "begin"] {
                if let Some(regex) = rule.get(field).and_then(|v| v.as_str()) {
                    literal_words(regex, &mut grammar_words);
                }
            }
        }
        for token in ALLOWLIST {
            grammar_words.remove(*token);
        }

        // The authoritative vocabulary, derived from the parser's own tables: the
        // config keyword surface, the registry's trigger and worker kinds, and each
        // provider's settings keys. `skills` is recognised via `take_list` with no
        // key table, so it is named explicitly here.
        let registry = ProviderRegistry::builtin();
        let mut authoritative: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        for word in afkd_config::dsl_keywords() {
            authoritative.insert(word.to_string());
        }
        for kind in registry.trigger_kinds() {
            authoritative.insert(kind.to_string());
        }
        for kind in registry.worker_kinds() {
            authoritative.insert(kind.to_string());
        }
        for key in afkd_trello::settings_keys() {
            authoritative.insert(key.to_string());
        }
        for key in afkd_gitea::settings_keys() {
            authoritative.insert(key.to_string());
        }
        for key in afkd_gitlab::settings_keys() {
            authoritative.insert(key.to_string());
        }
        for key in afkd_github::settings_keys() {
            authoritative.insert(key.to_string());
        }
        for key in afkd_claude::settings_keys() {
            authoritative.insert(key.to_string());
        }
        for key in afkd_sandbox::settings_keys() {
            authoritative.insert(key.to_string());
        }
        authoritative.insert("skills".to_string());

        // The Proof direction: a parser keyword the grammar does not highlight.
        let missing: Vec<&String> = authoritative.difference(&grammar_words).collect();
        assert!(
            missing.is_empty(),
            "parser keywords are not highlighted by the VS Code grammar (add them to \
             tools/vscode-afkd/syntaxes/afkd.tmLanguage.json): {missing:?}"
        );
        // The staleness direction: a grammar word the parser no longer recognises.
        let stale: Vec<&String> = grammar_words.difference(&authoritative).collect();
        assert!(
            stale.is_empty(),
            "the VS Code grammar highlights words the parser does not recognise \
             (remove them from tools/vscode-afkd/syntaxes/afkd.tmLanguage.json, or \
             allowlist them in this test if deliberate): {stale:?}"
        );
    }

    #[test]
    fn skill_prep_declares_the_claude_staging_subdir_and_project_root() {
        // ADR-0017 §4/§8 Revision §2: the assembled skill-prep config (a) maps the
        // claude worker kind to its declared scratch-relative staging subdir (read
        // from the provider, not spelled here) and leaves an unknown kind unmapped
        // (no skills concept), and (b) resolves the project search root under
        // `<service root>/.afkd/skills`.
        let cfg = load_src(r#"service s { work_dir "/repo"; trigger interval { } }"#);
        let prep = skill_prep_for(&cfg.services[0]);
        assert_eq!(
            prep.staging_subdir(afkd_claude::WORKER_KIND),
            Some(afkd_claude::skill_staging_subdir())
        );
        assert_eq!(prep.staging_subdir("no-such-kind"), None);
        // The project root (search root 1) is the service root joined with the
        // committed-skills subdir — a real, resolvable name would link from there.
        let prep_root = skill_prep_for(&cfg.services[0]);
        // A name resolves nowhere here (no SKILL.md planted), so it is dropped — the
        // resolution stays well-defined when neither the project root nor the user
        // root holds the name.
        let fs = afkd_system::RealFileSystem::new();
        assert!(prep_root
            .resolve(&["nonexistent/skill".into()], &fs)
            .is_empty());
    }

    #[test]
    fn skill_prep_resolves_a_bundled_skill_via_the_user_home_root() {
        // ADR-0017 §5: the user tier `~/.afkd/skills` (root 2) resolves a skill
        // planted there. Drive the REAL `skill_prep_for` against a temp `$HOME` with
        // a `trello` tree under `~/.afkd/skills`, so this proves resolution finds an
        // override there (a physical root, shadowing the bundled embed).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        let user_skill = tmp.path().join(".afkd").join("skills").join("trello");
        std::fs::create_dir_all(&user_skill).expect("seed user skill dir");
        let src = repo_bundled_skill_dir();
        std::fs::copy(src.join("SKILL.md"), user_skill.join("SKILL.md")).expect("copy SKILL.md");
        std::fs::copy(
            src.join("post_comment.py"),
            user_skill.join("post_comment.py"),
        )
        .expect("copy post_comment.py");
        std::fs::copy(
            src.join("list_comments.py"),
            user_skill.join("list_comments.py"),
        )
        .expect("copy list_comments.py");

        let prior = swap_home(Some(tmp.path().to_str().expect("utf8 temp path")));
        let cfg =
            load_src(r#"service s { work_dir "/no-project-skills-here"; trigger interval { } }"#);
        let prep = skill_prep_for(&cfg.services[0]);
        let fs = afkd_system::RealFileSystem::new();
        let resolved = prep.resolve(&["trello".into()], &fs);
        restore_home(prior);

        assert_eq!(resolved.len(), 1, "the bundled skill resolves via root 2");
        assert_eq!(resolved[0].name, "trello");
        assert_eq!(resolved[0].dir(), Some(user_skill.as_path()));
    }

    #[test]
    fn skill_prep_root_2_derives_from_afkd_home_when_set() {
        // ADR-0020 §9: root 2 (`<home>/.afkd/skills`) follows the `home_dir` anchor,
        // so when `$AFKD_HOME` is set it is `$AFKD_HOME/.afkd/skills` — the
        // `$HOME`-less escape hatch reaches an override skill there. Plant the skill
        // under an `$AFKD_HOME` temp dir, point `$HOME` at a DIFFERENT (unseeded) dir,
        // and prove resolution finds it via the override tier.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let afkd_home = tempfile::tempdir().expect("tempdir");
        let other_home = tempfile::tempdir().expect("tempdir");
        let user_skill = afkd_home.path().join(".afkd").join("skills").join("trello");
        std::fs::create_dir_all(&user_skill).expect("seed user skill dir");
        let src = repo_bundled_skill_dir();
        std::fs::copy(src.join("SKILL.md"), user_skill.join("SKILL.md")).expect("copy SKILL.md");
        std::fs::copy(
            src.join("post_comment.py"),
            user_skill.join("post_comment.py"),
        )
        .expect("copy post_comment.py");
        std::fs::copy(
            src.join("list_comments.py"),
            user_skill.join("list_comments.py"),
        )
        .expect("copy list_comments.py");

        let prior = swap_afkd_home(afkd_home.path().to_str(), other_home.path().to_str());
        let cfg =
            load_src(r#"service s { work_dir "/no-project-skills-here"; trigger interval { } }"#);
        let prep = skill_prep_for(&cfg.services[0]);
        let fs = afkd_system::RealFileSystem::new();
        let resolved = prep.resolve(&["trello".into()], &fs);
        restore_home(prior);

        assert_eq!(resolved.len(), 1, "root 2 derives from $AFKD_HOME");
        assert_eq!(resolved[0].dir(), Some(user_skill.as_path()));
    }

    #[test]
    fn skill_prep_precedence_project_root_shadows_user_root() {
        // ADR-0020 §6: precedence is preserved with root 3 gone — a project-local
        // skill (root 1, `<service root>/.afkd/skills`) of the same name shadows the
        // user's (root 2, `~/.afkd/skills`). Plant the SAME skill name under both
        // roots and assert `skill_prep_for` resolves it from the PROJECT dir.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let project = tmp.path().join("project");

        // Same skill name under each root, distinguishable by its dir path.
        let user_skill = home.join(".afkd").join("skills").join("dup").join("skill");
        let project_skill = project
            .join(".afkd")
            .join("skills")
            .join("dup")
            .join("skill");
        for dir in [&user_skill, &project_skill] {
            std::fs::create_dir_all(dir).expect("seed skill dir");
            std::fs::write(dir.join("SKILL.md"), "---\ndescription: d\n---\n").expect("write");
        }

        let prior = swap_home(Some(home.to_str().expect("utf8 home")));
        let src = format!(
            r#"service s {{ work_dir "{}"; trigger interval {{ }} }}"#,
            project.display()
        );
        let cfg = load_src(&src);
        let prep = skill_prep_for(&cfg.services[0]);
        let fs = afkd_system::RealFileSystem::new();
        let resolved = prep.resolve(&["dup/skill".into()], &fs);
        restore_home(prior);

        assert_eq!(resolved.len(), 1, "the duplicated name resolves once");
        assert_eq!(
            resolved[0].dir(),
            Some(project_skill.as_path()),
            "project root (1) shadows the user root (2)"
        );
    }

    #[test]
    fn skill_prep_resolves_a_skill_from_the_embed() {
        // ADR-0062 amendment: a real bundled skill (`trello`) with NOTHING planted in
        // any physical root resolves from the compiled-in embed — the lowest-precedence
        // virtual root wired by `skill_prep_for`. Its source is `Bundled` (no on-disk
        // dir), which is what per-run staging extracts straight from the binary.
        //
        // The user tier is **absent**, not merely empty (ADR-0062 §13: the bootstrap
        // does not create it), so this also pins that root 2 is silently skipped when
        // missing — no error, no warning — exactly like the never-created root 1.
        use afkd_engine::skills::SkillSource;
        let _guard = ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        bootstrap_into(tmp.path()).expect("bootstrap the temp home");
        assert!(
            !tmp.path().join(".afkd").join("skills").exists(),
            "the user tier is absent even after a bootstrap"
        );

        let prior = swap_home(Some(tmp.path().to_str().expect("utf8 temp path")));
        let cfg =
            load_src(r#"service s { work_dir "/no-project-skills-here"; trigger interval { } }"#);
        let prep = skill_prep_for(&cfg.services[0]);
        let fs = afkd_system::RealFileSystem::new();
        let resolved = prep.resolve(&["trello".into()], &fs);
        restore_home(prior);

        assert_eq!(
            resolved.len(),
            1,
            "the bundled skill resolves via the embed"
        );
        assert_eq!(resolved[0].name, "trello");
        assert_eq!(
            resolved[0].source,
            SkillSource::Bundled,
            "with no physical override it resolves to the embed"
        );
    }

    #[test]
    fn skill_prep_precedence_override_shadows_the_embed() {
        // ADR-0062 amendment: an override in root 2 (`~/.afkd/skills`) always wins over
        // the bundled embed. Plant a `trello` skill under the user tier — hand-created,
        // which since ADR-0062 §13 is the only way that tier comes to exist — and
        // assert `skill_prep_for` resolves it from the OVERRIDE (a physical `Root`),
        // not the embed.
        use afkd_engine::skills::SkillSource;
        let _guard = ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        let override_skill = tmp.path().join(".afkd").join("skills").join("trello");
        std::fs::create_dir_all(&override_skill).expect("seed override skill dir");
        std::fs::write(
            override_skill.join("SKILL.md"),
            "---\ndescription: d\n---\n",
        )
        .expect("write");

        let prior = swap_home(Some(tmp.path().to_str().expect("utf8 temp path")));
        let cfg =
            load_src(r#"service s { work_dir "/no-project-skills-here"; trigger interval { } }"#);
        let prep = skill_prep_for(&cfg.services[0]);
        let fs = afkd_system::RealFileSystem::new();
        let resolved = prep.resolve(&["trello".into()], &fs);
        restore_home(prior);

        assert_eq!(resolved.len(), 1, "the name resolves once");
        assert_eq!(
            resolved[0].source,
            SkillSource::Root(override_skill),
            "the override tier (root 2) shadows the bundled embed"
        );
    }

    /// The repo's bundled `trello` skill dir (the embed source `afkd unpack-skills`
    /// writes into the user-home skills root), relative to this crate's
    /// manifest: `<root>/skills/trello`.
    fn repo_bundled_skill_dir() -> PathBuf {
        PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../skills/trello"))
    }

    #[test]
    fn build_services_wires_daily_and_hourly() {
        // The two new core wall-clock kinds resolve through the registry next to
        // interval — a service on each builds with no vendor and no spawn (ADR-0016).
        let cfg = load_src(
            r#"
            service report {
              work_dir "/repo"
              trigger daily { at "09:00" "17:00"; days mon tue wed thu fri; timezone "Europe/Amsterdam" }
              run { run_cmd "true" }
            }
            service sweep {
              work_dir "/repo"
              trigger hourly { at ":15" ":45"; between "08:00" "20:00" }
              run { run_cmd "true" }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let services = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("valid wall-clock providers");
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].name, "report");
        assert_eq!(services[1].name, "sweep");
    }

    #[test]
    fn build_services_rejects_a_bad_daily_time() {
        // A malformed `at` time is a load-time InvalidSetting tagged to the daily
        // kind — the same provider-validation path interval/trello take.
        let cfg = load_src(r#"service r { trigger daily { at "9:00" } run { run_cmd "true" } }"#);
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("expected a bad daily time to fail validation");
        };
        match err {
            ConfigError::InvalidSetting { kind, key, .. } => {
                assert_eq!(kind, DAILY_KIND);
                assert_eq!(key, "at");
            }
            other => panic!("expected InvalidSetting, got {other:?}"),
        }
    }

    #[test]
    fn build_services_rejects_an_hourly_without_at() {
        // `at` is required for hourly; its absence is an InvalidSetting.
        let cfg = load_src(
            r#"service r { trigger hourly { between "08:00" "20:00" } run { run_cmd "true" } }"#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("expected a missing hourly `at` to fail validation");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, ref key, .. } if kind == HOURLY_KIND && key == "at"),
            "{err:?}"
        );
    }

    #[test]
    fn build_services_wires_a_watch_trigger() {
        // A valid `fswatch` service constructs through the same `build_services` path
        // (FS-free: the lazy source defers the OS watch to arm time, so this builds
        // even though the watched root may be absent on the building host).
        let cfg = load_src(
            r#"service docs {
                work_dir "/tmp/afkd-watch-example"
                trigger fswatch { paths "content"; events modify; debounce 200ms }
                run { run_cmd "true" }
            }"#,
        );
        let process_groups = ChildProcessGroups::new();
        let services = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("valid watch provider");
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].name, "docs");
    }

    #[test]
    fn build_services_rejects_a_bad_watch_event_kind() {
        // An unknown `events` token is an InvalidSetting tagged to the watch kind —
        // the same provider-validation path the other triggers take.
        let cfg = load_src(
            r#"service r { work_dir "/tmp"; trigger fswatch { paths "x"; events touch } run { run_cmd "true" } }"#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("expected a bad watch event kind to fail validation");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, ref key, .. } if kind == FSWATCH_KIND && key == "events"),
            "{err:?}"
        );
    }

    #[test]
    fn build_services_rejects_a_watch_without_paths() {
        // `paths` is required for watch; its absence is an InvalidSetting.
        let cfg = load_src(
            r#"service r { work_dir "/tmp"; trigger fswatch { debounce 1s } run { run_cmd "true" } }"#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("expected a missing watch `paths` to fail validation");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, ref key, .. } if kind == FSWATCH_KIND && key == "paths"),
            "{err:?}"
        );
    }

    #[test]
    fn build_services_rejects_an_unknown_worker_kind() {
        let cfg = load_src(
            r#"
            agent bot { worker github-cli }
            service tick { trigger interval { } }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("expected an unknown-worker-kind error");
        };
        assert!(
            matches!(err, ConfigError::UnknownKind { ref role, .. } if role == "worker"),
            "{err:?}"
        );
    }

    #[test]
    fn build_services_rejects_an_unknown_trigger_kind_with_a_suggestion() {
        // The same unified variant serves triggers, and the suggestion is
        // computed from the registry's registered kinds (no dead `None`).
        let cfg = load_src(r#"service tick { trigger intervl { } }"#);
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("expected an unknown-trigger-kind error");
        };
        match err {
            ConfigError::UnknownKind {
                role,
                kind,
                suggestion,
                ..
            } => {
                assert_eq!(role, "trigger");
                assert_eq!(kind, "intervl");
                assert_eq!(suggestion.as_deref(), Some("interval"));
            }
            other => panic!("expected UnknownKind, got {other:?}"),
        }
    }

    #[test]
    fn build_services_validates_call_site_override_variants() {
        // A retuning override resolves to an effective agent variant the worker
        // provider validates up front, the SAME path as a named agent: a bad
        // override worker setting is therefore a load-time InvalidSetting with the
        // override's source line, before anything runs (ADR-0007 §5.1).
        let cfg = load_src(
            r#"
            agent coder { worker claude { effort low } }
            service tick {
              trigger interval { }
              run { run_agent coder { worker { effort ludicrous } } }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("expected the override variant to fail provider validation");
        };
        match err {
            ConfigError::InvalidSetting { kind, key, .. } => {
                assert_eq!(kind, afkd_claude::WORKER_KIND);
                assert_eq!(key, "effort");
            }
            other => panic!("expected InvalidSetting, got {other:?}"),
        }
    }

    #[test]
    fn build_services_accepts_a_valid_call_site_override() {
        // A valid override merges cleanly and validates: the effective variant
        // (definition + override) passes the provider, so the config loads.
        let cfg = load_src(
            r#"
            agent coder { worker claude { effort low; model sonnet } }
            service tick {
              trigger interval { }
              run { run_agent coder { prompt """ship it"""; worker { model opus } } }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("a valid override variant validates");
    }

    #[test]
    fn resolved_agents_skips_a_retuning_call_to_an_unknown_agent() {
        // A retuning `run_agent` override that names an agent no `agent` block defines has
        // no base to build a variant from — that is the interpreter's fault to report at
        // run time (ADR-0007 §5.1), so `resolved_agents` registers nothing for it and does
        // not panic. The unknown name simply never enters the resolved set; the one defined
        // agent is still present.
        let cfg = load_src(
            r#"
            agent coder { worker claude { effort low } }
            service tick {
              trigger interval { }
              run { run_agent ghost { worker { model opus } } }
            }
            "#,
        );
        let agents = resolved_agents(&cfg);
        let has_coder = agents.iter().any(|a| a.name == "coder");
        let has_ghost = agents.iter().any(|a| a.name.starts_with("ghost"));
        assert!(has_coder, "the defined agent is resolved");
        assert!(!has_ghost, "an unknown retuning agent registers no variant");
    }

    #[test]
    fn collect_retuning_descends_into_in_parallel_bodies() {
        // Regression (ADR-0015 Slice 1): a retuning `run_agent` override nested
        // inside an `in_parallel` body MUST be collected/registered. Before the fix
        // `collect_retuning` skipped `in_parallel` bodies, so this retune went
        // unregistered — its effective variant was never validated/registered and
        // the interpreter would fault at run time recomputing a variant name that no
        // built worker answered to. The walk now descends into `in_parallel`, so the
        // nested retune is present in the collected set.
        let cfg = load_src(
            r#"
            agent coder { worker claude { effort low } }
            service tick {
              trigger interval { }
              run {
                in_parallel { run_agent coder { worker { model opus } } }
              }
            }
            "#,
        );
        let calls = retuning_calls(&cfg);
        assert!(
            calls
                .iter()
                .any(|(name, over)| name == "coder" && over.retunes()),
            "the in_parallel-nested retune must be collected, got {calls:?}"
        );
    }

    #[test]
    fn a_retuning_call_registers_the_same_variant_from_init_and_cleanup_as_from_run() {
        // A retuning `run_agent` override in `init` or `cleanup` is registered exactly as one
        // in `run` is. It has to be: an unregistered variant is not a fault at run time — the
        // worker resolves the unknown name to its **default** config
        // (`ClaudeWorker::run`'s `configs.get(..).unwrap_or(&default)`), silently dropping
        // the override — and its settings skip the load-time validation `resolved_agents`
        // promises. Written as a parity assertion over one fixture rather than three
        // hand-written expectations: the three bodies carry the *same* override (nested one
        // level deeper each time), so the registered variant names must be one and the same.
        let cfg = load_src(
            r#"
            agent coder { worker claude { effort low } }
            service tick {
              trigger interval { }
              init { run_agent coder { worker { model opus } } }
              run {
                in_env { LOG "1" } { run_agent coder { worker { model opus } } }
              }
              cleanup {
                in_parallel {
                  in_sandbox open { run_agent coder { worker { model opus } } }
                }
              }
            }
            sandbox open { network host }
            "#,
        );
        // All three calls retune the same base with the same override, so they fold to one
        // content-named variant — collected three times, registered once.
        let calls = retuning_calls(&cfg);
        assert_eq!(
            calls.len(),
            3,
            "init, run and cleanup each contribute their retune, got {calls:?}"
        );
        let variants: Vec<String> = resolved_agents(&cfg)
            .into_iter()
            .map(|a| a.name)
            .filter(|n| n != "coder")
            .collect();
        assert_eq!(
            variants,
            vec![cfg.agents[0].effective_variant(&calls[0].1).name],
            "one registered variant, the same one every body names"
        );
    }

    #[test]
    fn sandbox_registry_pairs_each_name_with_its_opaque_policy() {
        // The registry is key-blind (ADR-0015 §2): each defined sandbox name pairs
        // with its opaque policy tree, moved whole — no intent key is read.
        let cfg = load_src(
            r#"
            sandbox repo-only { network none; read_write "/repo" }
            sandbox open { network host }
            workflow w { in_sandbox repo-only { run_cmd "true" } }
            "#,
        );
        let registry = sandbox_registry(&cfg.sandboxes);
        assert_eq!(registry.len(), 2);
        let (name, policy) = &registry[0];
        assert_eq!(name, "repo-only");
        assert_eq!(policy.policy(), &cfg.sandboxes[0].policy);
    }

    #[test]
    fn uses_in_sandbox_tracks_application_via_scopes_only() {
        // A service is "sandboxed" iff its reachable bodies apply an `in_sandbox`
        // scope (ADR-0015 §2/§3) — defining a `sandbox` but never wrapping with it
        // is NOT confinement; wrapping (even via a reachable workflow) is.
        let cfg = load_src(
            r#"
            sandbox repo-only { network none }
            workflow ship { in_sandbox repo-only { run_cmd "true" } }
            service applies {
              trigger interval { }
              run { run_workflow ship }
            }
            service defines_only {
              trigger interval { }
              run { run_cmd "true" }
            }
            "#,
        );
        let by_name = |n: &str| cfg.services.iter().find(|s| s.name == n).unwrap();
        let registry = sandbox_registry(&cfg.sandboxes);
        assert!(uses_in_sandbox(&cfg, by_name("applies"), &registry));
        assert!(!uses_in_sandbox(&cfg, by_name("defines_only"), &registry));
    }

    #[test]
    fn build_services_rejects_a_malformed_sandbox_policy_at_load() {
        // A malformed sandbox policy (here the removed `enforcement` key, now
        // unknown — ADR-0011 §5) fails HERMETICALLY at load with a source line,
        // not at first spawn (the well-formedness guarantee, preserved via
        // afkd_sandbox::validate in build_services). Every *defined* policy is
        // validated up front, whether or not an `in_sandbox` step uses it.
        let cfg = load_src(
            r#"
            sandbox bad { network none; enforcement required }
            workflow w { in_sandbox bad { run_cmd "true" } }
            service s { work_dir "/repo"; trigger interval { } run { run_workflow w } }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        match build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) {
            Err(ConfigError::InvalidSetting { kind, problem, .. }) => {
                assert_eq!(kind, "sandbox");
                assert!(
                    problem.contains("unknown setting `enforcement`"),
                    "{problem}"
                );
            }
            Err(other) => panic!("expected a load-time InvalidSetting, got {other:?}"),
            Ok(_) => panic!("a malformed sandbox policy must fail at load, not build"),
        }
    }

    /// Build a config's service graph and walk it for host requirements — the
    /// EXACT `doctor` front-half (`build_services` then `gather_host_requirements`),
    /// so the gather tests exercise the real graph-walk over stored node data.
    fn gather_for(src: &str) -> Vec<HostRequirement> {
        let cfg = load_src(src);
        let process_groups = ChildProcessGroups::new();
        let services = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("constructs");
        gather_host_requirements(&services)
    }

    #[test]
    fn gather_collects_a_claude_executable_requirement() {
        // A config wiring a claude agent declares an executable requirement for
        // `claude` — captured at the construct boundary as node data and read back
        // by the graph-walk, with no construct named here (ADR-0014 §7).
        let reqs = gather_for(
            r#"
            agent coder { worker claude { } }
            service tick {
              trigger interval { }
              run { run_agent coder { prompt "hi" } }
            }
            "#,
        );
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                HostRequirement::Executable { program, .. } if program == "claude"
            )),
            "expected a claude executable requirement, got {reqs:?}"
        );
        // No sandbox declared ⇒ no Confinable requirement.
        assert!(!reqs
            .iter()
            .any(|r| matches!(r, HostRequirement::Confinable { .. })));
    }

    #[test]
    fn gather_collects_a_confinable_requirement_for_a_service_applying_a_sandbox() {
        // A service whose reachable bodies apply a policy via `in_sandbox`
        // contributes one Confinable requirement (the applied policy's stack),
        // expressed against the existing carriage (ADR-0015 §2).
        let reqs = gather_for(
            r#"
            sandbox repo-only { network none; read_write "/repo" }
            service s {
              work_dir "/repo"
              trigger interval { }
              run { in_sandbox repo-only { run_cmd "true" } }
            }
            "#,
        );
        let confinables: Vec<_> = reqs
            .iter()
            .filter(|r| matches!(r, HostRequirement::Confinable { .. }))
            .collect();
        assert_eq!(confinables.len(), 1, "one applied sandbox ⇒ one probe");
        // The requirement carries the applied policy NAME (`in_sandbox repo-only`),
        // threaded through for `doctor` to name the sandbox check by its policy.
        assert!(
            matches!(confinables[0], HostRequirement::Confinable { name, .. } if name == "repo-only"),
            "the confinable requirement names its policy: {confinables:?}"
        );
    }

    #[test]
    fn gather_is_silent_when_a_sandbox_is_defined_but_never_applied() {
        // ADR-0015 §2: defining a `sandbox` is not confinement — only an
        // `in_sandbox` scope applies one. A config that defines a policy but never
        // wraps with it declares NO Confinable probe.
        let reqs = gather_for(
            r#"
            sandbox repo-only { network none }
            service s { trigger interval { } run { run_cmd "true" } }
            "#,
        );
        assert!(
            !reqs
                .iter()
                .any(|r| matches!(r, HostRequirement::Confinable { .. })),
            "an unused sandbox declares no probe: {reqs:?}"
        );
    }

    #[test]
    fn gather_is_silent_for_an_interval_only_config() {
        // No claude worker, no sandbox: nothing to probe. Triggers declare nothing
        // (they do not implement `DeclaresHostNeeds`, their only dependency is the
        // network, out of scope) — the SoC payoff (silence by omission).
        let reqs = gather_for(r#"service tick { trigger interval { } run { run_cmd "true" } }"#);
        assert!(
            reqs.is_empty(),
            "interval-only config declares nothing: {reqs:?}"
        );
    }

    #[test]
    fn gather_dedupes_identical_sandbox_stacks() {
        // Two services applying the same named sandbox ⇒ one Confinable probe (the
        // graph-walk de-duplicates identical requirement data across nodes).
        let reqs = gather_for(
            r#"
            sandbox repo-only { network none }
            service a {
              work_dir "/repo"
              trigger interval { }
              run { in_sandbox repo-only { run_cmd "true" } }
            }
            service b {
              work_dir "/repo"
              trigger interval { }
              run { in_sandbox repo-only { run_cmd "true" } }
            }
            "#,
        );
        let confinables = reqs
            .iter()
            .filter(|r| matches!(r, HostRequirement::Confinable { .. }))
            .count();
        assert_eq!(confinables, 1, "identical stacks de-duplicate");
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
            r#"
            agent a {{ worker claude {{ skills forge other }} }}
            service s {{
              work_dir "{}"
              trigger interval {{ }}
              run {{ run_agent a {{ prompt "x" }} }}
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

    // --- ADR-0017 §5: an unresolvable `skills` name (validate warns / doctor fails) ---

    /// The live case, verbatim: an agent declaring the namespaced near-miss
    /// `trello/commenting` of the bundled `trello`. Written to `path` with the given
    /// `work_dir`, so one source drives both the static pass and the `doctor`
    /// front-half.
    fn unbundled_skill_src(work_dir: &std::path::Path) -> String {
        format!(
            "agent bot {{ worker claude {{ skills trello/commenting }} }}\n\
             service discuss {{\n\
             \x20 work_dir \"{}\"\n\
             \x20 trigger interval {{ }}\n\
             \x20 run {{ run_agent bot {{ prompt \"x\" }} }}\n\
             }}\n",
            work_dir.display()
        )
    }

    /// Every [`ConfigWarning::UnbundledSkill`] in a report, unwrapped to the tuple the
    /// assertions read — so a test names the fields it cares about, not the variant
    /// shape.
    fn unbundled_warnings(
        report: &ValidationReport,
    ) -> Vec<(&str, &str, SkillOrigin, usize, &std::path::Path)> {
        report
            .warnings
            .iter()
            .filter_map(|w| match w {
                ConfigWarning::UnbundledSkill {
                    agent,
                    skill,
                    origin,
                    line,
                    file,
                } => Some((
                    agent.as_str(),
                    skill.as_str(),
                    *origin,
                    *line,
                    file.as_path(),
                )),
                _ => None,
            })
            .collect()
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
    fn validate_report_warns_on_an_unbundled_skill_name() {
        // The live typo earns exactly one warning naming the skill
        // AND the agent it was declared on, located at the `agent` header line and
        // stamped with the root config path — and ZERO errors, because a hard error
        // here would reject a config that is correct on a host whose skills root holds
        // the name.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("selfdev.conf");
        std::fs::write(&path, unbundled_skill_src(tmp.path())).expect("write config");
        let report = validate_report(&path);
        assert!(
            report.errors.is_empty(),
            "a warning, never a fault: {:?}",
            report.errors
        );
        assert_eq!(
            unbundled_warnings(&report),
            vec![(
                "bot",
                "trello/commenting",
                SkillOrigin::Definition,
                1,
                path.as_path()
            )],
        );
    }

    #[test]
    fn doctor_front_half_fails_an_unresolvable_skill() {
        // The same source through the EXACT front-half `doctor` uses (`build_services`
        // → `gather_host_requirements`), then the real probe.
        let tmp = tempfile::tempdir().expect("tempdir");
        let reqs = gather_for(&unbundled_skill_src(tmp.path()));
        let findings = skill_findings(&reqs);
        assert_eq!(findings.len(), 1, "one declared skill ⇒ one row: {reqs:?}");
        let (target, outcome, reason) = &findings[0];
        assert_eq!(target, "trello/commenting");
        assert_eq!(*outcome, ProbeOutcome::NotReady);
        assert!(
            reason.contains(
                &tmp.path()
                    .join(".afkd/skills/trello/commenting/SKILL.md")
                    .display()
                    .to_string()
            ),
            "the project tier is named: {reason}"
        );
        assert!(reason.contains("the bundled skills"), "{reason}");
        assert!(
            !probe_host(&reqs, None, &ChildProcessGroups::new()).is_ready(),
            "an unresolvable skill fails the gate"
        );
    }

    #[test]
    fn validate_and_doctor_are_clean_for_a_bundled_skill() {
        // The correctly-spelled `skills trello` raises no warning on `validate`
        // and passes `doctor` off the embed alone — no skills root planted anywhere.
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = unbundled_skill_src(tmp.path()).replace("trello/commenting", "trello");
        let path = tmp.path().join("selfdev.conf");
        std::fs::write(&path, &src).expect("write config");
        let report = validate_report(&path);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(unbundled_warnings(&report), vec![]);
        assert_eq!(
            skill_findings(&gather_for(&src)),
            vec![(
                "trello".to_string(),
                ProbeOutcome::Ready,
                "provided by the bundled skills".to_string()
            )],
        );
    }

    #[test]
    fn validate_ignores_a_project_skills_root() {
        // Plant the skill under the SERVICE's
        // own `.afkd/skills` — the first tier the run resolves against — and the static
        // pass must STILL warn. This is the one scenario where a stat leaking into
        // `validate` would change the answer, so it goes red the moment one does.
        // (Structurally reinforced: `collect_unbundled_skill_warnings` takes no
        // `FileSystem` and no root, so it cannot stat; this pins that the caller
        // does not either.)
        let tmp = tempfile::tempdir().expect("tempdir");
        let planted = tmp.path().join(".afkd/skills/trello/commenting");
        std::fs::create_dir_all(&planted).expect("skill dir");
        std::fs::write(planted.join("SKILL.md"), "---\nname: commenting\n---\n")
            .expect("write SKILL.md");
        let path = tmp.path().join("selfdev.conf");
        std::fs::write(&path, unbundled_skill_src(tmp.path())).expect("write config");
        let report = validate_report(&path);
        let warnings = unbundled_warnings(&report);
        assert_eq!(
            warnings.len(),
            1,
            "validate is config-only: a planted project root cannot silence it",
        );
        assert_eq!(warnings[0].1, "trello/commenting");
    }

    #[test]
    fn an_unbundled_skill_in_the_user_root_warns_but_passes_doctor() {
        // A name absent
        // from the embed but present in `$AFKD_HOME/skills` WARNS in `validate` (which
        // may not stat, so it cannot know better) and PASSES `doctor` (which may, and
        // does). A change that hard-errors in `validate` cannot pass this test. The
        // user-root half also pins hermeticity's second tier: the planted root is
        // reachable and still does not silence the warning.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let home = tempfile::tempdir().expect("tempdir");
        let planted = home.path().join(".afkd/skills/team/helper");
        std::fs::create_dir_all(&planted).expect("skill dir");
        std::fs::write(planted.join("SKILL.md"), "---\nname: helper\n---\n")
            .expect("write SKILL.md");
        let work = tempfile::tempdir().expect("tempdir");
        let src = unbundled_skill_src(work.path()).replace("trello/commenting", "team/helper");
        let path = work.path().join("selfdev.conf");
        std::fs::write(&path, &src).expect("write config");

        let prior = swap_afkd_home(Some(&home.path().display().to_string()), None);
        let report = validate_report(&path);
        let findings = skill_findings(&gather_for(&src));
        restore_home(prior);
        let warnings = unbundled_warnings(&report);

        assert_eq!(
            warnings.len(),
            1,
            "validate cannot prove a name absent — it warns regardless of the root",
        );
        assert_eq!(warnings[0].1, "team/helper");
        assert_eq!(
            findings,
            vec![(
                "team/helper".to_string(),
                ProbeOutcome::Ready,
                format!("found at {}", planted.join("SKILL.md").display()),
            )],
            "doctor stats the user root and passes it",
        );
    }

    #[test]
    fn a_skill_requirement_names_each_distinct_tier_once() {
        // The two physical roots COINCIDE when a service's `work_dir` IS the afkd home
        // — both resolve to `<home>/.afkd/skills` — a layout the shipped default config
        // itself produces. The declared candidates dedupe, so the not-ready reason names
        // each tier once rather than listing the same path twice; with distinct roots
        // both are still named, because a reader has to know where to put the skill.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let home = tempfile::tempdir().expect("tempdir");
        let coincident = unbundled_skill_src(home.path());
        let elsewhere = tempfile::tempdir().expect("tempdir");
        let distinct = unbundled_skill_src(elsewhere.path());

        let prior = swap_afkd_home(Some(&home.path().display().to_string()), None);
        let coincident = skill_findings(&gather_for(&coincident));
        let distinct = skill_findings(&gather_for(&distinct));
        restore_home(prior);

        let manifest = home
            .path()
            .join(".afkd/skills/trello/commenting/SKILL.md")
            .display()
            .to_string();
        assert_eq!(
            coincident[0].2.matches(&manifest).count(),
            1,
            "the coinciding roots are one tier, named once: {coincident:?}"
        );
        assert!(
            distinct[0].2.contains(&manifest)
                && distinct[0].2.contains(
                    &elsewhere
                        .path()
                        .join(".afkd/skills/trello/commenting/SKILL.md")
                        .display()
                        .to_string()
                ),
            "distinct roots are both named: {distinct:?}"
        );
    }

    #[test]
    fn validate_report_warns_on_a_call_site_skills_override() {
        // A typo in a call-site `worker { skills … }` override is
        // its own declaration and is caught too — located at the enclosing `service`
        // header (no `Step` carries a line) and worded as an override, so the reader
        // knows to look inside that construct. The nested body pins that the walk
        // descends `times`/`in_parallel`; the definition's correctly-spelled `trello`
        // raises nothing.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("selfdev.conf");
        std::fs::write(
            &path,
            format!(
                "agent bot {{ worker claude {{ skills trello }} }}\n\
                 service discuss {{\n\
                 \x20 work_dir \"{}\"\n\
                 \x20 trigger interval {{ }}\n\
                 \x20 run {{\n\
                 \x20   times 2 {{\n\
                 \x20     in_parallel {{ run_agent bot {{ worker {{ skills trello/commenting }} }} }}\n\
                 \x20   }}\n\
                 \x20 }}\n\
                 }}\n",
                tmp.path().display()
            ),
        )
        .expect("write config");
        let report = validate_report(&path);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(
            unbundled_warnings(&report),
            vec![(
                "bot",
                "trello/commenting",
                SkillOrigin::CallSite,
                2,
                path.as_path()
            )],
            "the base `trello` is bundled and silent; the override's typo is not",
        );
    }

    #[test]
    fn doctor_front_half_fails_a_call_site_skill_override() {
        // A call-site override rides `resolved_agents` as its own
        // agent variant, so its skills are declared — and its typo fails — exactly like
        // a definition's. Both names are declared here (the base variant's `trello` and
        // the override variant's `trello/commenting`), so the assertion is that the
        // typo's row is the failing one.
        let tmp = tempfile::tempdir().expect("tempdir");
        let reqs = gather_for(&format!(
            "agent bot {{ worker claude {{ skills trello }} }}\n\
             service discuss {{\n\
             \x20 work_dir \"{}\"\n\
             \x20 trigger interval {{ }}\n\
             \x20 run {{ run_agent bot {{ worker {{ skills trello/commenting }} }} }}\n\
             }}\n",
            tmp.path().display()
        ));
        let findings = skill_findings(&reqs);
        assert!(
            findings.contains(&(
                "trello".to_string(),
                ProbeOutcome::Ready,
                "provided by the bundled skills".to_string()
            )),
            "the definition's bundled skill is ready: {findings:?}"
        );
        let failed: Vec<&String> = findings
            .iter()
            .filter(|(_, outcome, _)| *outcome == ProbeOutcome::NotReady)
            .map(|(target, _, _)| target)
            .collect();
        assert_eq!(failed, vec!["trello/commenting"], "{findings:?}");
    }

    #[test]
    fn bundled_membership_agrees_across_the_validate_and_doctor_paths() {
        // The two surfaces fold the SAME datum — "does the embed carry this name" —
        // through two paths: the static pass's `is_bundled_skill` and the declaration's
        // `SkillPrep::is_bundled` over the injected embed. A drift between them would
        // make `validate` warn about a name `doctor` calls bundled (or worse, the
        // reverse). Compared as VALUES over one adversarial fixture list, not against
        // hand-written expectations.
        let config = load_src(
            "service s {\n  work_dir \"/repo\"\n  trigger interval { }\n  run { run_cmd \"true\" }\n}\n",
        );
        let prep = skill_prep_for(&config.services[0]);
        for name in [
            "trello",             // really bundled
            "trello/commenting",  // the live typo: a namespaced near-miss
            "trello\\commenting", // the other separator the flatten maps
            "校閲/査読",          // unicode/wide
            "",                   // empty
            &"a".repeat(512),     // very long
        ] {
            assert_eq!(
                is_bundled_skill(name),
                prep.is_bundled(name),
                "the validate and doctor paths disagree on `{name}`",
            );
        }
        // …and the fixture is not vacuous: it holds both answers.
        assert!(is_bundled_skill("trello"));
        assert!(!is_bundled_skill("trello/commenting"));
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
            r#"
            agent a {{ worker claude {{ skills broken }} }}
            service s {{
              work_dir "{}"
              trigger interval {{ }}
              run {{ run_agent a {{ prompt "x" }} }}
            }}
            "#,
            tmp.path().display()
        );
        let cfg = load_src(&src);
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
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

    #[test]
    fn an_absent_skill_executable_makes_doctor_not_ready() {
        // ADR-0044/0014: a skill-declared executable that does not resolve on PATH
        // makes the host non-ready. The probe treats every `Executable` identically, so
        // a guaranteed-absent sentinel faithfully exercises the same absent→NotReady
        // chain `python3`/`git` flow through (CI hosts HAVE those, and mutating `PATH`
        // in a parallel test is racy).
        let pg = ChildProcessGroups::new();
        let report = probe_host(
            &[HostRequirement::Executable {
                program: "afkd-surely-absent-skill-executable-zzq".to_string(),
                probe_args: vec![SKILL_PROBE_ARG.to_string()],
            }],
            None,
            &pg,
        );
        assert!(
            !report.is_ready(),
            "an absent executable is not ready: {report:?}"
        );
        assert_eq!(report.findings.len(), 1, "one probe ran");
        assert_eq!(report.findings[0].outcome, ProbeOutcome::NotReady);
    }

    /// The stdlib modules the bundled skills are allowed to import (ADR-0044),
    /// seeded from what they actually import across all five skills (top-level names
    /// only — `http.client` → `http`, `urllib.parse` → `urllib`). A future skill
    /// importing a new *stdlib* module fails the enforcement test until this list is
    /// extended — the intended, conscious gate, not a bug.
    const PY_STDLIB_ALLOWLIST: &[&str] = &[
        "argparse",
        "datetime",
        "hashlib",
        "http",
        "json",
        "os",
        "re",
        "subprocess",
        "sys",
        "time",
        "urllib",
        "uuid",
    ];

    /// The top-level module names a Python source imports (ADR-0044 enforcement):
    /// each `import`/`from` line reduced to its first dotted segment. Handles
    /// `import a`, `import a.b`, `import a as x`, `import a, b`, `from a import b`,
    /// and `from a.b import c`. A relative import (`from . import x`) has no
    /// top-level name and contributes nothing.
    fn python_top_level_imports(src: &str) -> Vec<String> {
        let mut modules = Vec::new();
        let mut push_top = |dotted: &str| {
            if let Some(top) = dotted.split('.').next() {
                if !top.is_empty() {
                    modules.push(top.to_string());
                }
            }
        };
        for line in src.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("import ") {
                for item in rest.split(',') {
                    // Drop any ` as alias` suffix, keep the dotted module path.
                    let name = item.split_whitespace().next().unwrap_or("");
                    push_top(name);
                }
            } else if let Some(rest) = line.strip_prefix("from ") {
                let module = rest.split_whitespace().next().unwrap_or("");
                push_top(module);
            }
        }
        modules
    }

    /// The imported top-level modules **not** on the allowlist (ADR-0044): empty ⇒
    /// stdlib-only.
    fn non_allowlisted_imports(src: &str, allow: &[&str]) -> Vec<String> {
        python_top_level_imports(src)
            .into_iter()
            .filter(|m| !allow.contains(&m.as_str()))
            .collect()
    }

    #[test]
    fn python_top_level_imports_parses_the_import_forms() {
        // The parser reduces every recognised form to its first dotted segment.
        let src = "\
import json
import http.client
import urllib.parse as up
import os, sys
from datetime import timezone
from urllib.request import urlopen
from . import helper
";
        assert_eq!(
            python_top_level_imports(src),
            vec![
                "json".to_string(),
                "http".to_string(),
                "urllib".to_string(),
                "os".to_string(),
                "sys".to_string(),
                "datetime".to_string(),
                "urllib".to_string(),
            ]
        );
    }

    #[test]
    fn stdlib_check_flags_a_planted_non_stdlib_import() {
        // The catches-bad half (ADR-0044): a planted non-stdlib import is
        // reported. The fixture lives only in this in-memory string — never in a real
        // skill (their sources are unchanged).
        assert_eq!(
            non_allowlisted_imports("import json\nimport requests\n", PY_STDLIB_ALLOWLIST),
            vec!["requests".to_string()]
        );
    }

    #[test]
    fn bundled_skill_python_is_stdlib_only() {
        // The passes-clean half (ADR-0044): every `*.py` in the compiled-in
        // bundled skills imports only allowlisted stdlib modules. Runs over the embed
        // (`bundled_skills()`), so it needs no on-disk dependency and rides the normal
        // `cargo test --locked` path.
        for skill in bundled_skills() {
            for file in &skill.files {
                if file.relpath.extension().and_then(|e| e.to_str()) != Some("py") {
                    continue;
                }
                let src = std::str::from_utf8(file.contents).expect("skill .py is UTF-8");
                let bad = non_allowlisted_imports(src, PY_STDLIB_ALLOWLIST);
                assert!(
                    bad.is_empty(),
                    "{}/{} imports non-stdlib modules {:?}",
                    skill.relpath.display(),
                    file.relpath.display(),
                    bad
                );
            }
        }
    }

    #[test]
    fn doctor_short_circuits_an_invalid_config_without_probing() {
        // An unknown trigger kind fails construction: doctor returns the ConfigError
        // and never probes the host (ADR-0014 §3).
        let dir = std::env::temp_dir().join(format!("afkd-doctor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("bad.conf");
        std::fs::write(&path, "service s { trigger bogus { } }").expect("write config");
        let err = doctor(&path).expect_err("invalid config short-circuits");
        assert!(matches!(err, ConfigError::UnknownKind { .. }), "{err:?}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn doctor_on_an_interval_only_config_is_ready() {
        // No host need declared ⇒ vacuously ready (empty report).
        let dir = std::env::temp_dir().join(format!("afkd-doctor-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("ok.conf");
        std::fs::write(&path, r#"service s { trigger interval { } }"#).expect("write config");
        let report = doctor(&path).expect("a valid config probes");
        assert!(report.is_ready());
        assert!(report.findings.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn doctor_on_a_claude_config_probes_the_executable() {
        // A claude-wiring config probes for `claude` on PATH. On a host without it,
        // the report is not-ready with a claude finding; with it, ready. Either way
        // exactly one claude finding is produced (the probe ran).
        let dir = std::env::temp_dir().join(format!("afkd-doctor-cl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("claude.conf");
        std::fs::write(
            &path,
            r#"
            agent coder { worker claude { } }
            service s { trigger interval { } run { run_agent coder { prompt "hi" } } }
            "#,
        )
        .expect("write config");
        let report = doctor(&path).expect("a valid config probes");
        assert_eq!(
            report
                .findings
                .iter()
                .filter(|f| f.label == "claude")
                .count(),
            1,
            "the claude executable was probed exactly once"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn probe_confiner_matches_platform_availability() {
        // The doctor sandbox probe selects the SAME backend `run` does: present iff
        // a platform backend is available (ADR-0014 §7 reuses ADR-0011 §6/§8).
        assert_eq!(probe_confiner().is_some(), bwrap_available());
    }

    #[test]
    fn build_services_rejects_a_bad_vendor_setting() {
        let cfg = load_src(
            r#"
            agent bot { worker { effort ludicrous } }
            service tick { trigger interval { } }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) else {
            panic!("expected a bad-setting error");
        };
        match err {
            ConfigError::InvalidSetting { kind, key, .. } => {
                assert_eq!(kind, afkd_claude::WORKER_KIND);
                assert_eq!(key, "effort");
            }
            other => panic!("expected InvalidSetting, got {other:?}"),
        }
    }

    /// Serialises the `$HOME`-mutating tests below: `std::env::set_var`/`remove_var`
    /// are process-global, so a test that swaps `HOME` to drive `default_config_path`
    /// must not run concurrently with another doing the same. (Mirrors xtask's
    /// `ENV_LOCK`; other tests in this binary that read `home_dir` via
    /// `skill_prep_for` do not depend on root 2's contents, so they are unaffected.)
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The saved prior state of BOTH home-anchor vars (ADR-0020 §9), so a test that
    /// mutates them under `ENV_LOCK` can restore the global env exactly afterwards.
    struct HomeEnv {
        afkd_home: Option<std::ffi::OsString>,
        home: Option<std::ffi::OsString>,
    }

    /// Set one env var to `val` (or remove it when `None`).
    fn set_or_remove(key: &str, val: Option<&str>) {
        match val {
            Some(v) => unsafe { std::env::set_var(key, v) },
            None => unsafe { std::env::remove_var(key) },
        }
    }

    /// Point `$HOME` at `val` (or remove it when `None`) AND **always remove**
    /// `$AFKD_HOME`, so a stray override in the developer's environment cannot
    /// perturb a `$HOME`-based assertion. Returns the prior state of both vars for
    /// [`restore_home`]. (For the override case use [`swap_afkd_home`].)
    fn swap_home(val: Option<&str>) -> HomeEnv {
        let prior = HomeEnv {
            afkd_home: std::env::var_os("AFKD_HOME"),
            home: std::env::var_os("HOME"),
        };
        set_or_remove("AFKD_HOME", None);
        set_or_remove("HOME", val);
        prior
    }

    /// Set `$AFKD_HOME` to `afkd` and `$HOME` to `home` (each removed when
    /// `None`), returning the prior state of both for [`restore_home`]. Used by the
    /// precedence tests that exercise the override winning over (or falling back to)
    /// `$HOME`.
    fn swap_afkd_home(afkd: Option<&str>, home: Option<&str>) -> HomeEnv {
        let prior = HomeEnv {
            afkd_home: std::env::var_os("AFKD_HOME"),
            home: std::env::var_os("HOME"),
        };
        set_or_remove("AFKD_HOME", afkd);
        set_or_remove("HOME", home);
        prior
    }

    fn restore_home(prior: HomeEnv) {
        match prior.afkd_home {
            Some(v) => unsafe { std::env::set_var("AFKD_HOME", v) },
            None => unsafe { std::env::remove_var("AFKD_HOME") },
        }
        match prior.home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    // --- ADR-0020 §9: the `home_dir()` anchor precedence (AFKD_HOME > HOME) ----

    #[test]
    fn home_dir_afkd_home_wins_over_home() {
        // ADR-0020 §9: `$AFKD_HOME` is the explicit override and wins when both are
        // set, so a `$HOME`-less deploy (or one that just wants a different home) can
        // name its own anchor.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(Some("/var/lib/afkd"), Some("/home/tester"));
        let got = home_dir();
        restore_home(prior);
        assert_eq!(got, Some(PathBuf::from("/var/lib/afkd")));
    }

    #[test]
    fn home_dir_falls_back_to_home_when_afkd_home_empty() {
        // ADR-0020 §9: an empty/whitespace-only `$AFKD_HOME` counts as UNSET, so the
        // anchor falls back to `$HOME` (the override does not shadow with a blank).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(Some("   "), Some("/home/tester"));
        let got = home_dir();
        restore_home(prior);
        assert_eq!(got, Some(PathBuf::from("/home/tester")));
    }

    #[test]
    fn home_dir_is_none_when_home_empty_and_no_afkd_home() {
        // ADR-0020 §9: an empty/whitespace-only `$HOME` with no `$AFKD_HOME` is no
        // anchor at all — `None`, NOT a relative `.afkd/` dropped into the CWD (the
        // known empty-`$HOME` bug this slice also fixes).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(None, Some(""));
        let got = home_dir();
        restore_home(prior);
        assert_eq!(got, None);
    }

    #[test]
    fn home_dir_is_none_when_both_unset() {
        // ADR-0020 §9: neither anchor set ⇒ no home ⇒ `None` (the fatal case the
        // bootstrap/default-config turn into a structured `HomeUnset`).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(None, None);
        let got = home_dir();
        restore_home(prior);
        assert_eq!(got, None);
    }

    #[test]
    fn default_config_path_is_home_dot_afkd_afkd_conf() {
        // ADR-0020 §2: with `$HOME` set (and no override), the default resolves to the
        // absolute `$HOME/.afkd/afkd.conf` — built from the shared `.afkd`/filename
        // constants, so the spelling is asserted end-to-end here. `swap_home` also
        // clears any stray `$AFKD_HOME` so the developer's env cannot perturb it.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_home(Some("/home/tester"));
        let got = default_config_path().expect("HOME set ⇒ a default path");
        restore_home(prior);
        assert_eq!(got, PathBuf::from("/home/tester/.afkd/afkd.conf"));
    }

    #[test]
    fn default_config_path_uses_afkd_home_when_set() {
        // ADR-0020 §9: when `$AFKD_HOME` is set it anchors the default config —
        // `$AFKD_HOME/.afkd/afkd.conf` — overriding `$HOME` entirely.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(Some("/var/lib/afkd"), Some("/home/tester"));
        let got = default_config_path().expect("AFKD_HOME set ⇒ a default path");
        restore_home(prior);
        assert_eq!(got, PathBuf::from("/var/lib/afkd/.afkd/afkd.conf"));
    }

    #[test]
    fn default_config_path_errors_when_home_is_unset() {
        // ADR-0020 §2/§7: `$HOME` unset ⇒ no home to anchor the default ⇒ the
        // app-owned, structured `DefaultConfigPathError::HomeUnset` fault (which the CLI
        // renders through the config banner ⇒ exit 1), never a silent relative
        // fall-back. The fault lives here in the app, not the `$HOME`-blind config core.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_home(None);
        let err = default_config_path().expect_err("HOME unset ⇒ an error");
        restore_home(prior);
        assert!(matches!(err, DefaultConfigPathError::HomeUnset), "{err:?}");
        // The message names BOTH home-anchor vars (ADR-0020 §9) so the operator knows
        // what to set, and the path literal is built from the shared `.afkd`/filename
        // constants.
        let message = err.to_string();
        assert!(message.contains("$AFKD_HOME"), "{message}");
        assert!(message.contains("$HOME"), "{message}");
        assert!(
            message.contains(".afkd/afkd.conf"),
            "the default-path literal, built from AFKD_HOME_SUBDIR/CONFIG_FILENAME: {message}"
        );
    }

    // --- ADR-0020 §3/§4: the first-run bootstrap --------------------------------

    use std::os::unix::fs::PermissionsExt;

    /// The seeded `.afkd` paths beneath a bootstrapped home, for assertions
    /// (ADR-0062 amendment: the config — the persistent `skills_system` reconcile
    /// tier is retired, and the user `skills/` tier is not created either, §13).
    struct AfkdPaths {
        afkd: PathBuf,
        /// The user tier `~/.afkd/skills` — never created by the bootstrap.
        skills: PathBuf,
        config: PathBuf,
    }

    fn afkd_paths(home: &Path) -> AfkdPaths {
        let afkd = home.join(".afkd");
        let skills = afkd.join("skills");
        let config = afkd.join("afkd.conf");
        AfkdPaths {
            afkd,
            skills,
            config,
        }
    }

    #[test]
    fn bootstrap_into_fresh_home_seeds_config_and_no_skills_tier() {
        // ADR-0062 §13: a fresh home gets the `.afkd` tree and the embedded config
        // template — but NOT the user `skills/` tier (a permanently-empty dir until
        // something puts content there), and no `skills_system` tier or marker (that
        // reconcile apparatus is retired; bundled skills come from the binary).
        let home = tempfile::TempDir::new().expect("tempdir");
        bootstrap_into(home.path()).expect("fresh bootstrap succeeds");

        let p = afkd_paths(home.path());
        assert!(p.afkd.is_dir(), "the ~/.afkd/ tree exists");
        assert!(
            !p.skills.exists(),
            "the ~/.afkd/skills/ tier is not created by the bootstrap"
        );
        // No system tier is created any more.
        assert!(
            !p.afkd.join("skills_system").exists(),
            "the retired skills_system tier is not created"
        );

        // The seeded config is the embedded template, and it parses + validates
        // (the same structural pass `validate` makes).
        assert!(p.config.is_file(), "the config was seeded");
        assert_eq!(
            std::fs::read_to_string(&p.config).expect("read config"),
            CONFIG_TEMPLATE,
            "the seeded config is the embedded template verbatim"
        );
        validate(&p.config).expect("the seeded template validates");
    }

    #[test]
    fn bootstrap_into_is_idempotent() {
        // ADR-0062 amendment/§13: a second bootstrap on a seeded home is a no-op —
        // the config is untouched and the `skills/` tier stays absent (it is never
        // created, let alone seeded).
        let home = tempfile::TempDir::new().expect("tempdir");
        bootstrap_into(home.path()).expect("first bootstrap");

        let p = afkd_paths(home.path());
        let config_before = std::fs::read_to_string(&p.config).expect("read config");

        bootstrap_into(home.path()).expect("second bootstrap is a no-op");

        assert!(p.config.is_file());
        assert_eq!(
            std::fs::read_to_string(&p.config).expect("read config"),
            config_before,
            "the config is untouched on a second bootstrap"
        );
        assert!(
            !p.skills.exists(),
            "the skills tier stays absent across bootstraps"
        );
    }

    #[test]
    fn bootstrap_does_not_recreate_a_deleted_skills_tier() {
        // ADR-0062 §13: the user's `rm -rf ~/.afkd/skills` sticks. Bootstrap, plant a
        // tier the way `afkd unpack-skills`/the user would, delete it, bootstrap
        // again — it stays gone (and the config is still there, proving the second
        // bootstrap really ran rather than the assertion passing vacuously).
        let home = tempfile::TempDir::new().expect("tempdir");
        bootstrap_into(home.path()).expect("first bootstrap");

        let p = afkd_paths(home.path());
        std::fs::create_dir_all(p.skills.join("mine")).expect("plant a tier");
        std::fs::remove_dir_all(&p.skills).expect("the user deletes the tier");

        bootstrap_into(home.path()).expect("second bootstrap");
        assert!(
            !p.skills.exists(),
            "a deleted skills tier is not silently recreated"
        );
        assert!(p.config.is_file(), "the bootstrap did run (config present)");
    }

    #[test]
    fn bootstrap_never_overwrites_an_existing_config() {
        // ADR-0020 §3: a pre-existing config — even sentinel/edited content — is left
        // untouched (never clobbered on start).
        let home = tempfile::TempDir::new().expect("tempdir");
        let p = afkd_paths(home.path());
        std::fs::create_dir_all(&p.afkd).expect("mk .afkd");
        let sentinel = "# my own edited config\n";
        std::fs::write(&p.config, sentinel).expect("pre-write config");

        bootstrap_into(home.path()).expect("bootstrap over an existing config");
        assert_eq!(
            std::fs::read_to_string(&p.config).expect("read config"),
            sentinel,
            "the user's config is untouched"
        );
    }

    #[test]
    fn bootstrap_never_writes_the_user_skills_tier() {
        // ADR-0062 §3: bootstrap never seeds or overwrites the override tier
        // (`~/.afkd/skills`) — a hand-made tier is now the only way it comes to exist
        // (§13). A user file planted there is byte-identical afterwards, and bootstrap
        // adds nothing else under it (only the planted dir).
        let home = tempfile::TempDir::new().expect("tempdir");
        let p = afkd_paths(home.path());
        let mine = p.skills.join("mine");
        std::fs::create_dir_all(&mine).expect("pre-create user skill dir");
        let sentinel = mine.join("SKILL.md");
        std::fs::write(&sentinel, "do not touch").expect("pre-write sentinel");

        bootstrap_into(home.path()).expect("bootstrap over an existing user skill dir");
        assert!(sentinel.is_file(), "the user's file survives");
        assert_eq!(
            std::fs::read_to_string(&sentinel).expect("read sentinel"),
            "do not touch",
            "the user's override is byte-identical (never overwritten)"
        );
        // Bootstrap wrote nothing else under the override tier — only `mine/` exists.
        let entries: Vec<_> = std::fs::read_dir(&p.skills)
            .expect("read skills/")
            .map(|e| e.expect("dir entry").file_name())
            .collect();
        assert_eq!(
            entries,
            vec![std::ffi::OsString::from("mine")],
            "bootstrap adds nothing to the override tier: {entries:?}"
        );
    }

    #[test]
    fn bootstrap_io_failure_surfaces_the_offending_path() {
        // ADR-0020 §3: a genuine I/O failure aborts with a structured `BootstrapError`
        // carrying the path. Here the home's `.afkd` slot is blocked by a *file*, so
        // `create_dir_all(<home>/.afkd)` fails with a path-bearing error.
        let home = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(home.path().join(".afkd"), "i am a file, not a dir")
            .expect("block .afkd with a file");

        let err = bootstrap_into(home.path()).expect_err("bootstrap must fail");
        match err {
            BootstrapError::Io { path, .. } => {
                assert!(
                    path.starts_with(home.path().join(".afkd")),
                    "the error names the offending path: {}",
                    path.display()
                );
            }
            other => panic!("expected a structured Io error, got {other:?}"),
        }
    }

    #[test]
    fn bootstrap_error_io_display_names_the_path() {
        // The `Io` variant's Display carries the offending path so the operator sees
        // exactly what could not be written.
        let err = BootstrapError::Io {
            path: PathBuf::from("/some/where/.afkd"),
            source: std::io::Error::other("boom"),
        };
        let message = err.to_string();
        assert!(message.contains("/some/where/.afkd"), "{message}");
        assert!(message.contains("boom"), "{message}");
    }

    #[test]
    fn bootstrap_home_errors_when_home_is_unset() {
        // ADR-0020 §2/§3: the public wrapper resolves the real `$HOME`; unset ⇒ the
        // structured `BootstrapError::HomeUnset` (rendered through the config banner).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_home(None);
        let err = bootstrap_home().expect_err("HOME unset ⇒ an error");
        restore_home(prior);
        assert!(matches!(err, BootstrapError::HomeUnset), "{err:?}");
        let message = err.to_string();
        assert!(message.contains("$AFKD_HOME"), "{message}");
        assert!(message.contains("$HOME"), "{message}");
    }

    #[test]
    fn bootstrap_home_wrapper_seeds_the_real_home() {
        // ADR-0020 §3: the thin wrapper resolves `$HOME` and delegates to
        // `bootstrap_into` — pointed at a temp `$HOME` it seeds the config there,
        // proving the real-`$HOME` shim is wired (never the developer's home).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let home = tempfile::TempDir::new().expect("tempdir");
        let prior = swap_home(home.path().to_str());
        let result = bootstrap_home();
        restore_home(prior);
        result.expect("bootstrap_home seeds the (temp) real home");
        assert!(
            home.path().join(".afkd").join("afkd.conf").is_file(),
            "the wrapper seeded the temp $HOME"
        );
    }

    #[test]
    fn bootstrap_home_seeds_the_afkd_home_override() {
        // ADR-0020 §9: the wrapper resolves through `home_dir`, so `$AFKD_HOME`
        // (winning over `$HOME`) is the seeded home — the `$HOME`-less escape hatch.
        // Point `$AFKD_HOME` at one temp dir and `$HOME` at a DIFFERENT one, then
        // prove ONLY the override is seeded.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let override_home = tempfile::TempDir::new().expect("tempdir");
        let other_home = tempfile::TempDir::new().expect("tempdir");
        let prior = swap_afkd_home(override_home.path().to_str(), other_home.path().to_str());
        let result = bootstrap_home();
        restore_home(prior);
        result.expect("bootstrap_home seeds the AFKD_HOME-resolved home");
        assert!(
            override_home
                .path()
                .join(".afkd")
                .join("afkd.conf")
                .is_file(),
            "the override home ($AFKD_HOME) was seeded"
        );
        assert!(
            !other_home.path().join(".afkd").exists(),
            "$HOME was NOT seeded when the override wins"
        );
    }

    // --- ADR-0062 amendment: `afkd unpack-skills` --------------------------------

    #[test]
    fn unpack_skills_writes_every_bundled_skill_into_a_fresh_tier() {
        // Into an absent `~/.afkd/skills`, `unpack_skills` writes every bundled skill —
        // manifest present, helper scripts executable (§4) — and reports the dest +
        // count. This is the explicit ownership path that replaced the reconcile tier.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let home = tempfile::TempDir::new().expect("tempdir");
        let prior = swap_home(home.path().to_str());
        let report = unpack_skills();
        restore_home(prior);

        let report = report.expect("unpack into a fresh home succeeds");
        let skills = home.path().join(".afkd").join("skills");
        assert_eq!(report.dest, skills);
        assert_eq!(
            report.count,
            bundled_skills().len(),
            "every bundled skill is unpacked"
        );
        let trello = skills.join("trello");
        assert!(
            trello.join("SKILL.md").is_file(),
            "the manifest is unpacked"
        );
        for helper_name in ["post_comment.py", "list_comments.py"] {
            let helper = trello.join(helper_name);
            assert!(helper.is_file(), "the {helper_name} helper is unpacked");
            let mode = std::fs::metadata(&helper)
                .expect("helper metadata")
                .permissions()
                .mode();
            assert!(
                mode & 0o111 != 0,
                "{helper_name} must be executable (mode {mode:o})"
            );
        }
    }

    #[test]
    fn unpack_skills_accepts_an_existing_empty_tier() {
        // An empty `~/.afkd/skills` (one the user made, or left behind after clearing
        // it out) is a valid target — git-clone semantics only refuse a NON-empty dir.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let home = tempfile::TempDir::new().expect("tempdir");
        std::fs::create_dir_all(home.path().join(".afkd").join("skills"))
            .expect("pre-create empty skills tier");
        let prior = swap_home(home.path().to_str());
        let report = unpack_skills();
        restore_home(prior);

        let report = report.expect("unpack into an empty tier succeeds");
        assert!(report.count > 0);
        assert!(home
            .path()
            .join(".afkd")
            .join("skills")
            .join("trello")
            .join("SKILL.md")
            .is_file());
    }

    #[test]
    fn unpack_skills_refuses_a_non_empty_tier() {
        // git-clone semantics: a `~/.afkd/skills` holding any entry is refused with
        // `TargetNotEmpty`, and the pre-existing content is left untouched.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let home = tempfile::TempDir::new().expect("tempdir");
        let skills = home.path().join(".afkd").join("skills");
        std::fs::create_dir_all(&skills).expect("mk skills");
        let mine = skills.join("mine.txt");
        std::fs::write(&mine, "do not touch").expect("plant a user file");

        let prior = swap_home(home.path().to_str());
        let result = unpack_skills();
        restore_home(prior);

        match result {
            Err(UnpackSkillsError::TargetNotEmpty { path }) => assert_eq!(path, skills),
            other => panic!("expected TargetNotEmpty, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(&mine).expect("read user file"),
            "do not touch",
            "the user's content is untouched"
        );
        assert!(!skills.join("trello").exists(), "nothing was unpacked");
    }

    #[test]
    fn unpack_skills_errors_when_no_home_anchor_is_set() {
        // No `$AFKD_HOME`/`$HOME` ⇒ the target cannot be located: a structured
        // `HomeUnset`, mirroring the bootstrap.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_home(None);
        let result = unpack_skills();
        restore_home(prior);
        assert!(
            matches!(result, Err(UnpackSkillsError::HomeUnset)),
            "{result:?}"
        );
    }

    // --- ADR-0028 cold reload: build_reload + confiner-presence guard ----------

    /// Write `src` to a temp config file and return its path (the dir is leaked for the
    /// test process lifetime — these are small, throwaway scratch files).
    fn temp_config(tag: &str, src: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("afkd-reload-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("afkd.conf");
        std::fs::write(&path, src).expect("write config");
        path
    }

    #[test]
    fn build_reload_is_ready_for_a_valid_edited_tree() {
        // A well-formed, unconfined reload builds Ready through the same construction
        // path `run`/`validate` take, against the retained (no-confiner) chokepoint.
        let path = temp_config(
            "ready",
            r#"service s { work_dir "/repo"; trigger interval { every "1s" } run { run_cmd "true" } }"#,
        );
        let groups = ChildProcessGroups::new();
        match build_reload(
            &path,
            &groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("loads + builds")
        {
            ReloadBuild::Ready { config, services } => {
                assert_eq!(config.services.len(), 1);
                assert_eq!(services.len(), 1);
            }
            ReloadBuild::Refused(why) => panic!("unexpected refusal: {why}"),
        }
    }

    #[test]
    fn build_reload_refuses_when_a_reload_newly_needs_a_confiner_the_chokepoint_lacks() {
        // Feedback #1: a `new()` (no-confiner) chokepoint + a reload that adds an
        // `in_sandbox` is REFUSED at reload time — either the unhonorable-sandbox refusal
        // (no bwrap) or the confiner-presence refusal (bwrap present but the running
        // chokepoint has none). Either way the last-good is untouched (no Ready).
        let path = temp_config(
            "needs-confiner",
            r#"
            sandbox repo-only { network none; read_write "/repo" }
            service s {
              work_dir "/repo"
              trigger interval { every "1s" }
              run { in_sandbox repo-only { run_cmd "true" } }
            }
            "#,
        );
        let groups = ChildProcessGroups::new(); // started without a confiner
        let build = build_reload(
            &path,
            &groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("loads");
        assert!(
            matches!(build, ReloadBuild::Refused(_)),
            "a reload that newly needs a confiner the chokepoint lacks must be refused"
        );
    }

    #[test]
    fn build_reload_is_ready_for_an_unconfined_reload_on_a_confiner_chokepoint() {
        // An unconfined reload on a confiner-installed chokepoint is honorable: the empty
        // policy composes to identity and the installed confiner is never consulted.
        let path = temp_config(
            "unconfined-on-confiner",
            r#"service s { work_dir "/repo"; trigger interval { every "1s" } run { run_cmd "true" } }"#,
        );
        let groups = ChildProcessGroups::with_confiner(Box::new(afkd_bwrap::BwrapConfiner));
        match build_reload(
            &path,
            &groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("loads + builds")
        {
            ReloadBuild::Ready { .. } => {}
            ReloadBuild::Refused(why) => panic!("unexpected refusal: {why}"),
        }
    }

    #[test]
    fn build_reload_is_ready_when_a_confiner_is_installed_and_still_needed() {
        // A sandboxed reload on a confiner-installed chokepoint is Ready — but only when
        // a backend is actually available on this host (selection probes it). Gated on
        // the live probe so the test is correct on a host without bwrap too.
        let path = temp_config(
            "confiner-needed",
            r#"
            sandbox repo-only { network none; read_write "/repo" }
            service s {
              work_dir "/repo"
              trigger interval { every "1s" }
              run { in_sandbox repo-only { run_cmd "true" } }
            }
            "#,
        );
        let groups = ChildProcessGroups::with_confiner(Box::new(afkd_bwrap::BwrapConfiner));
        let build = build_reload(
            &path,
            &groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("loads");
        if bwrap_available() {
            assert!(
                matches!(build, ReloadBuild::Ready { .. }),
                "honorable confinement builds"
            );
        } else {
            // No backend on this host: selection refuses regardless of the installed one.
            assert!(matches!(build, ReloadBuild::Refused(_)));
        }
    }

    #[test]
    fn build_reload_propagates_a_config_error() {
        // A malformed reload surfaces the structured ConfigError (exit-1 path), not a
        // Refused — the load layer fails before confiner selection.
        let path = temp_config("bad", r#"service s { trigger bogus { } }"#);
        let groups = ChildProcessGroups::new();
        // `ReloadBuild` is not `Debug` (it carries built services), so match rather than
        // `expect_err`.
        match build_reload(
            &path,
            &groups,
            &ActiveRuns::new(),
            None,
            None,
            LogFormat::Console,
        ) {
            Err(ConfigError::UnknownKind { role, .. }) => assert_eq!(role, "trigger"),
            Err(other) => panic!("unexpected error kind: {other:?}"),
            Ok(_) => panic!("a malformed reload must surface a ConfigError, not build"),
        }
    }

    // --- ADR-0028 cold reload: pure reconcile + effective-def drift ------------

    /// Build a config-of-record from `src` (empty recipe map — `reconcile` reads only
    /// the config + the running set).
    fn cor(src: &str) -> ConfigOfRecord {
        ConfigOfRecord {
            config: load_src(src),
            ..Default::default()
        }
    }

    /// A running set from the given names.
    fn running(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// [`super::reconcile`] under the **production** schema — the one the run backend passes.
    /// Shadows the glob import, so the rows below stay about reconcile rather than about the
    /// declaration seam (`reconcile_matrix` carries the tests that are).
    fn reconcile(old: &ConfigOfRecord, new: &Config, running: &HashSet<String>) -> Reconcile {
        super::reconcile(old, new, running, &crate::factories::BuiltinSchema)
    }

    #[test]
    fn reconcile_new_id_is_added() {
        // A brand-new id (not in old, not running) is `added` (inserted as Stopped).
        let old = cor(r#"service a { trigger interval { } run { run_cmd "x" } }"#);
        let new = load_src(
            r#"
            service a { trigger interval { } run { run_cmd "x" } }
            service b { trigger interval { } run { run_cmd "y" } }
            "#,
        );
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.added, vec!["b"]);
        assert_eq!(r.replaced, vec!["a"]);
        assert!(r.orphaned.is_empty() && r.adopted.is_empty());
    }

    #[test]
    fn reconcile_instance_count_change_is_ordinary_add_remove() {
        // ADR-0047: a changed `instances` count maps onto reconcile as plain
        // add/remove of the suffixed copies — no reconcile code knows `instances`.
        // `4→6` adds `bosse (5)`, `bosse (6)`; `6→3` drops `bosse (4..6)`.
        let svc = |n: usize| {
            format!(
                r#"service bosse {{ instances {n}; trigger interval {{ every 1h }} run {{ run_cmd "x" }} }}"#
            )
        };
        let four = cor(&svc(4));
        let six = load_src(&svc(6));
        let mut r = reconcile(&four, &six, &running(&[]));
        r.added.sort();
        assert_eq!(r.added, vec!["bosse (5)", "bosse (6)"]);

        let six = cor(&svc(6));
        let three = load_src(&svc(3));
        let mut r = reconcile(&six, &three, &running(&[]));
        r.dropped.sort();
        assert_eq!(r.dropped, vec!["bosse (4)", "bosse (5)", "bosse (6)"]);
    }

    #[test]
    fn reconcile_present_in_both_replaces_recipe() {
        let old = cor(r#"service a { trigger interval { } run { run_cmd "x" } }"#);
        let new = load_src(r#"service a { trigger interval { } run { run_cmd "x2" } }"#);
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.replaced, vec!["a"]);
        assert!(r.added.is_empty() && r.orphaned.is_empty());
    }

    #[test]
    fn reconcile_removed_running_id_is_orphaned() {
        // An id removed from the config but still running is `orphaned` (kept running).
        let old = load_src(
            r#"
            service a { trigger interval { } run { run_cmd "x" } }
            service b { trigger interval { } run { run_cmd "y" } }
            "#,
        );
        let old = ConfigOfRecord {
            config: old,
            ..Default::default()
        };
        let new = load_src(r#"service a { trigger interval { } run { run_cmd "x" } }"#);
        let r = reconcile(&old, &new, &running(&["a", "b"]));
        assert_eq!(r.orphaned, vec!["b"]);
        assert_eq!(r.replaced, vec!["a"]);
        assert!(r.dropped.is_empty(), "a running removed id is not dropped");
        // A removed id that is NOT running is `dropped`, never `orphaned` — the two are the
        // mutually-exclusive split of "removed".
        let r2 = reconcile(&old, &new, &running(&["a"]));
        assert!(r2.orphaned.is_empty());
        assert_eq!(r2.dropped, vec!["b"]);
    }

    #[test]
    fn reconcile_removed_stopped_id_is_dropped() {
        let old = load_src(
            r#"
            service a { trigger interval { } run { run_cmd "x" } }
            service b { trigger interval { } run { run_cmd "y" } }
            "#,
        );
        let old = ConfigOfRecord {
            config: old,
            ..Default::default()
        };
        let new = load_src(r#"service a { trigger interval { } run { run_cmd "x" } }"#);
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.dropped, vec!["b"]);
        assert!(
            r.orphaned.is_empty(),
            "a not-running removed id is dropped, not orphaned"
        );
        assert!(r.added.is_empty());
    }

    #[test]
    fn reconcile_transitional_removed_id_is_orphaned_not_dropped() {
        // A removed service caught mid-transition (Starting/Stopping) is `is_running_badge`,
        // so it lands in the running set → `orphaned`, never a second `dropped` variant.
        let old = cor(r#"service a { trigger interval { } run { run_cmd "x" } }"#);
        let new = load_src(r#"service z { trigger interval { } run { run_cmd "y" } }"#);
        // `a` is running (a Starting/Stopping badge is in the running set by membership).
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.orphaned, vec!["a"]);
        assert!(
            r.dropped.is_empty(),
            "a transitional removed id is orphaned, not dropped"
        );
    }

    #[test]
    fn reconcile_returning_id_adopts_the_orphan_without_duplicate() {
        // A returning id (back in the config) that is still running as an orphan is
        // `adopted` (re-bound), never `added` — so no duplicate is inserted.
        let old = cor(r#"service a { trigger interval { } run { run_cmd "x" } }"#);
        // `b` is running (a prior orphan) but absent from old.cor.config; the reload re-adds it.
        let new = load_src(
            r#"
            service a { trigger interval { } run { run_cmd "x" } }
            service b { trigger interval { } run { run_cmd "y" } }
            "#,
        );
        let r = reconcile(&old, &new, &running(&["a", "b"]));
        assert_eq!(r.adopted, vec!["b"]);
        assert!(
            r.added.is_empty(),
            "a returning running id is adopted, not added"
        );
    }

    /// The config-of-record a successful reload installs: the new config plus the stash
    /// `reconcile` handed back. Models the caller's wholesale swap (`reload_now`), which is
    /// what makes the stash lifecycle observable across a sequence of reloads.
    fn swap(new: Config, result: Reconcile) -> ConfigOfRecord {
        ConfigOfRecord {
            config: new,
            orphan_defs: Arc::new(OrphanStash::new(result.orphan_defs)),
        }
    }

    /// `a` alone, and `a` beside `b` — the two configs the stash tests reload between,
    /// orphaning `b` and (maybe) re-adopting it.
    const ONLY_A: &str = r#"service a { trigger interval { } run { run_cmd "x" } }"#;
    const A_AND_B: &str = r#"
        service a { trigger interval { } run { run_cmd "x" } }
        service b { trigger interval { } run { run_cmd "y" } }
        "#;

    /// The reload that orphans a still-running `b`, and the cor it installs: the stash now
    /// holds `b`'s effective def, snapshotted against the config that still defined it.
    fn orphan_b() -> ConfigOfRecord {
        let old = cor(A_AND_B);
        let r = reconcile(&old, &load_src(ONLY_A), &running(&["a", "b"]));
        assert_eq!(r.orphaned, vec!["b"]);
        let b = old
            .config
            .services
            .iter()
            .find(|s| s.name == "b")
            .expect("the fixture defines `b`");
        assert_eq!(
            r.orphan_defs.get("b"),
            Some(&effective_def(&old.config, b)),
            "orphaning stashes the def from the OLD config, before the swap"
        );
        swap(load_src(ONLY_A), r)
    }

    #[test]
    fn reconcile_drops_the_stashed_def_when_the_id_is_adopted() {
        // The stash answers one question, once: the adopt that reads it consumes it, so a
        // later orphan/adopt cycle starts from a fresh baseline rather than a stale one.
        let mid = orphan_b();
        let r = reconcile(&mid, &load_src(A_AND_B), &running(&["a", "b"]));
        assert_eq!(r.adopted, vec!["b"]);
        assert!(
            r.orphan_defs.is_empty(),
            "an adopted id's stashed def is dropped: {:?}",
            r.orphan_defs.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn reconcile_drops_a_dead_orphans_stashed_def() {
        // The orphan's instance died (a stop, or a crash — which emits no stop edge, so the
        // next reload is the only place it can be noticed): its entry goes, and no number of
        // further reloads brings it back. The "no unbounded growth" half of the invariant.
        let mut current = orphan_b();
        for _ in 0..3 {
            let r = reconcile(&current, &load_src(ONLY_A), &running(&["a"]));
            assert!(
                r.orphan_defs.is_empty(),
                "a dead orphan's stashed def must not survive a reload"
            );
            current = swap(load_src(ONLY_A), r);
        }

        // A *persistent* orphan — absent from both configs, still running — is not a leak:
        // it keeps exactly its one entry, the baseline a later adopt still has to compare
        // against. Reloading the same config repeatedly never accretes a second.
        let mut current = orphan_b();
        for _ in 0..3 {
            let r = reconcile(&current, &load_src(ONLY_A), &running(&["a", "b"]));
            assert_eq!(
                r.orphan_defs.keys().collect::<Vec<_>>(),
                vec!["b"],
                "a still-running orphan keeps exactly its stashed def"
            );
            current = swap(load_src(ONLY_A), r);
        }
    }

    #[test]
    fn a_reload_after_a_stop_edge_drop_is_a_no_op_for_that_name() {
        // The host releases a stopped orphan's stash entry on its stop edge (its
        // half is asserted in `host.rs`), so a reload that comes later has nothing left to
        // prune — and, being in neither config and in no running set, the name lands in no
        // bucket at all: no double-drop, no resurrection.
        let mid = orphan_b();
        assert!(
            mid.orphan_defs.release("b"),
            "the stop edge releases the live orphan's entry"
        );
        assert!(
            !mid.orphan_defs.release("b"),
            "a second stop edge for the same name releases nothing"
        );

        let r = reconcile(&mid, &load_src(ONLY_A), &running(&["a"]));
        for (bucket, names) in [
            ("added", &r.added),
            ("replaced", &r.replaced),
            ("orphaned", &r.orphaned),
            ("dropped", &r.dropped),
            ("adopted", &r.adopted),
            ("stale", &r.stale),
            ("changed", &r.changed),
        ] {
            assert!(
                !names.iter().any(|n| n == "b"),
                "the dropped orphan must not reappear in `{bucket}`: {names:?}"
            );
        }
        assert!(
            r.orphan_defs.is_empty(),
            "the released entry is not re-added by the reload: {:?}",
            r.orphan_defs.keys().collect::<Vec<_>>()
        );

        let after = swap(load_src(ONLY_A), r);
        let back = reconcile(&after, &load_src(A_AND_B), &running(&["a"]));
        assert_eq!(
            back.added,
            vec!["b"],
            "a returning id is added, not adopted"
        );
        assert!(
            back.adopted.is_empty(),
            "there is no live orphan left to adopt"
        );
    }

    #[test]
    fn reconcile_effective_def_drift_via_the_service_block_marks_stale() {
        // An edit to a running service's own body drifts its effective def → stale.
        let old = cor(r#"service a { trigger interval { } run { run_cmd "x" } }"#);
        let new = load_src(r#"service a { trigger interval { } run { run_cmd "EDITED" } }"#);
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.stale, vec!["a"]);
        assert_eq!(
            r.changed,
            vec!["a"],
            "running drift is also counted as changed"
        );
        // The same edit on a STOPPED service is never stale (running-only) but IS counted
        // as changed (drift detection is run-state-agnostic).
        let r2 = reconcile(&old, &new, &running(&[]));
        assert!(r2.stale.is_empty(), "stale is running-only");
        assert_eq!(
            r2.changed,
            vec!["a"],
            "stopped drift still counts as changed"
        );
    }

    #[test]
    fn reconcile_effective_def_drift_via_a_shared_agent_marks_every_referencing_service_stale() {
        // Editing a SHARED agent drifts the effective def of every running service that
        // references it — even though the service blocks themselves are byte-identical.
        let old = cor(r#"
            agent shared { worker claude { model opus } }
            service a { trigger interval { } run { run_agent shared } }
            service b { trigger interval { } run { run_agent shared } }
            "#);
        let new = load_src(
            r#"
            agent shared { worker claude { model sonnet } }
            service a { trigger interval { } run { run_agent shared } }
            service b { trigger interval { } run { run_agent shared } }
            "#,
        );
        let r = reconcile(&old, &new, &running(&["a", "b"]));
        let mut stale = r.stale.clone();
        stale.sort();
        assert_eq!(
            stale,
            vec!["a", "b"],
            "both referencing services drift via the shared agent"
        );
    }

    #[test]
    fn reload_flipping_autostart_on_a_running_service_does_not_stop_it() {
        // ADR-0043: `autostart` is initial-state-only. A reload that flips a
        // RUNNING service's `autostart` to `false` puts it in `replaced` — never
        // `added`/`orphaned` — so the reload issues no stop and no start (it never stops
        // a running service). Its one observable reload effect is the summary's changed
        // count, not the `*` badge: the running instance never reads `autostart`, so it
        // is not stale and a restart would accomplish nothing (ADR-0028 amendment).
        let old =
            cor(r#"service svc { autostart true; trigger interval { } run { run_cmd "x" } }"#);
        let new = load_src(
            r#"service svc { autostart false; trigger interval { } run { run_cmd "x" } }"#,
        );
        let r = reconcile(&old, &new, &running(&["svc"]));
        assert_eq!(r.replaced, vec!["svc"]);
        assert!(
            r.added.is_empty() && r.orphaned.is_empty(),
            "an autostart edit is neither an add nor an orphan"
        );
        assert_eq!(
            r.changed,
            vec!["svc"],
            "the definition differs → changed (the summary counts it)"
        );
        assert!(
            r.stale.is_empty(),
            "a running instance never reads `autostart` → not stale (and not stopped)"
        );
    }

    #[test]
    fn reconcile_unchanged_running_service_is_not_stale() {
        // An identical reload of a running service is replaced but NOT stale (no drift).
        let old = cor(r#"service a { trigger interval { } run { run_cmd "x" } }"#);
        let new = load_src(r#"service a { trigger interval { } run { run_cmd "x" } }"#);
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.replaced, vec!["a"]);
        assert!(
            r.stale.is_empty(),
            "an unchanged running service is not stale"
        );
        assert!(
            r.changed.is_empty(),
            "an unchanged replaced service is not counted as changed"
        );
    }

    #[test]
    fn effective_def_walks_every_nested_body_and_breaks_run_workflow_cycles() {
        // A service that reaches shared resources through every body-bearing step —
        // `in_sandbox`, both arms of an `if`/`else`, a `times` loop, `in_worktree`,
        // `in_env`, `in_parallel`, and a `run_workflow` whose target self-references
        // (a cycle the walk must break) — collects each distinct name exactly once.
        let config = load_src(
            r#"
            agent coder { }
            sandbox restricted { network none }
            workflow shared { run_agent coder }
            workflow looper { run_workflow looper }
            service svc {
              trigger interval { }
              init { in_sandbox restricted { run_workflow shared } }
              run {
                if run_cmd "true" {
                  times 3 { run_agent coder }
                } else {
                  run_workflow looper
                }
              }
              cleanup {
                in_worktree origin/main {
                  in_env { LOG "1" } { in_parallel { run_agent coder } }
                }
              }
            }
            "#,
        );
        let svc = config
            .services
            .iter()
            .find(|s| s.name == "svc")
            .expect("service svc");
        let def = effective_def(&config, svc);

        // The sandbox reached inside `init`'s `in_sandbox` body.
        assert_eq!(
            def.sandboxes.iter().map(|s| &s.name).collect::<Vec<_>>(),
            vec!["restricted"]
        );
        // `coder` is referenced several times (the `times` body, the `in_parallel`
        // body, and transitively through `shared`) but appears once, resolved.
        assert_eq!(
            def.agents.iter().map(|a| &a.name).collect::<Vec<_>>(),
            vec!["coder"]
        );
        // Both `shared` (from `init`) and `looper` (from the `else` arm) are reached;
        // `looper`'s self-referential `run_workflow` is cycle-broken, so the walk
        // terminates and each workflow is listed once (sorted by name).
        assert_eq!(
            def.workflows.iter().map(|w| &w.name).collect::<Vec<_>>(),
            vec!["looper", "shared"]
        );
    }

    /// The crate's two production step-walks — [`collect_reachable_refs`] (drift) and
    /// [`collect_in_sandbox_names`] (confinement) — must agree on which sandboxes a
    /// service reaches. A `foreach` body is the one place they diverged: the loop pass
    /// expands every `foreach` away before lowering, so a loaded `Config` cannot hold
    /// one and the arm is unreachable in practice — but the drift walk recurses it
    /// anyway, precisely so the invariant regressing is not silent, and confinement
    /// fails **open** (`select_confiner` ⇒ `Unconfined`, ADR-0011 §5) when it
    /// under-reports. So the node is spliced in by hand, and the assertion is the two
    /// walks reading the same fixture, not a hand-written expectation of either.
    #[test]
    fn a_sandbox_reached_only_through_a_foreach_body_is_seen_by_both_walks() {
        let mut config = load_src(
            r#"
            map repos { blog x
                        api y }
            sandbox repo-only { network none }
            service svc {
              trigger interval { every 1h }
              run { run_cmd "true" }
            }
            "#,
        );
        // The body is nested — an `in_env` around the `in_sandbox` — so the recursion is
        // exercised, not just the arm.
        let looped = Step::ForEach {
            vars: vec!["repo".into(), "hook".into()],
            map: "repos".into(),
            body: vec![Step::InEnv {
                bindings: vec![afkd_config::EnvBinding {
                    name: "LOG".into(),
                    value: "1".into(),
                    line: 0,
                }],
                body: vec![Step::InSandbox {
                    name: "repo-only".into(),
                    body: vec![Step::RunCmd {
                        cmd: "deploy".into(),
                        timeout: None,
                        detached: false,
                    }],
                }],
            }],
            line: 0,
        };
        let svc = config
            .services
            .iter_mut()
            .find(|s| s.name == "svc")
            .expect("service svc");
        svc.on_trigger = vec![looped];

        let svc = &config.services[0];
        let registry = sandbox_registry(&config.sandboxes);
        assert_eq!(
            effective_def(&config, svc)
                .sandboxes
                .iter()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>(),
            confinable_stacks(&config, svc, &registry)
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            "the drift walk and the confinement walk disagree on the reached sandboxes"
        );
        // And the value both read is the sandbox the loop body asks for — so the parity
        // above is not two empties agreeing.
        assert!(uses_in_sandbox(&config, svc, &registry));
        assert_eq!(
            confinable_stacks(&config, svc, &registry)
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            vec!["repo-only"]
        );
    }
}
