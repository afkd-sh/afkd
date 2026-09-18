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

use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use afkd_config::{
    instance_base, name_segment, Agent, AgentOverride, Config, ConfigError, ConfigLoader,
    ConfigWarning, Finding, LoadOutcome, PoolSpec, Sandbox, Service, SettingsTree, SettingsValue,
    SkillOrigin, Step,
};
use afkd_engine::active_runs::ActiveRuns;
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::queue::{Lane, QueueRegistry};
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
pub use paths::{default_config_path, DefaultConfigPathError, Family};
// afkd's directory vocabulary moved to the sibling `paths` module; the staying caller
// (`skill_prep_for`) and `mod tests` keep naming this one by bare name. The three
// per-family resolvers are reached as `paths::config_dir()` etc., so the family a call
// site belongs to is visible where it is used.
use paths::SKILLS_SUBDIR_LEAF;

mod plugins;
// The installed-plugin tier (ADR-0082). Only the registry's discovery constructors and
// `installed_plugins` reach it; every build function takes a `&ProviderRegistry` instead,
// so nothing on a build path ever walks the plugins root.
pub use plugins::{installed_plugins, PluginsReport};

mod fetch;
// The three source legs `install`/`update` resolve a plugin through (ADR-0082 §11) — a
// local copy, a `git clone`, a streamed `.tar.gz`. Reached only by `install`; nothing here
// is part of the crate's public API.

mod pluginindex;
// The names-not-code index `install` resolves a bare name through (ADR-0082 §11). Reached
// only by `install`, and only for a word that is neither a URL nor a path that exists —
// `update` never comes back here.
pub use pluginindex::IndexFault;

mod install;
// The three operator verbs that write the plugins root (ADR-0082 §10), beside the tier that
// reads it. Mirrors `unpack`: the whole fetch/validate/place/remove concern lives there and
// the CLI only routes and renders.
pub use install::{
    install_plugin, uninstall_plugin, update_plugins, InstallReport, PluginUpdate, PluginVerbError,
    UninstallReport, UpdateOutcome, UpdateReport,
};

mod pluginworker;
// The worker half of the plugin provider protocol (ADR-0082 §5), beside the tier that
// discovers the manifest declaring it. Reached only by `factories`, which constructs it
// for a manifest-declared `worker` kind; nothing here is part of the crate's public API.

mod plugintrigger;
// The trigger half of the same protocol (ADR-0082 §6): the `hello`/`poll`/`finish`
// exchange with one long-lived child, as a `ForgeUnits` half over the vendor-blind
// unit-drive spine. Reached only by `factories`, exactly as the worker half is.

mod plugincommand;
// The command half of ADR-0082 (amending §3): a `run_plugin` step dispatches to one
// per-invocation child over the same newline-delimited JSON wire. Reached only by the
// wiring below, which injects it as the engine's `PluginCommandRunner` seam.

mod companion;
// The companion half of ADR-0082: the daemon runs one child per `plugin NAME { … }` block,
// keeps it alive, and ends it on the way down. Reached only by `headless`, which owns the
// lifetime, and by `factories`, which folds the registry and the config into its specs.

mod factories;
// The vendor factory-wiring concern moved to the sibling `factories` module; the
// staying callers (`build_services`, `build_service`) and `mod tests` keep naming
// its items by bare name. Nothing here is part of the crate's public API.
pub use factories::ProviderRegistry;
use factories::{
    build_worker_router, validate_plugin_blocks, validate_plugin_commands, BuiltTrigger,
    ServiceCtx, TriggerProvision,
};

mod reconcile;
// The ADR-0028 reload reconcile model moved to the sibling `reconcile` module; the
// reload path reaches it through `headless`, and the only caller left here is the
// keyless gate (`thread_ref_errors`), which borrows its reachability walk so
// validation and drift read the same references.
use reconcile::{collect_reachable_refs, ReachableRefs};

mod confinement;
pub use confinement::{
    bwrap_available, select_confiner, ConfinementUnavailable, ConfinerSelection,
};

mod daemonlog;
pub(crate) use daemonlog::DaemonLog;

mod headless;
pub use headless::run_headless;

/// The `instances auto` pool controller (ADR-0047's `auto` amendment): the reporter
/// decorator that grows and retires a service's elastic pool while the daemon runs.
mod autoscale;

mod atomic;

mod status;
pub use status::{now_ms, render_status, StatusReport};

mod claims;
pub(crate) use claims::set_claim_journal;
pub use claims::FileClaimJournal;

mod due;
pub use due::FileDueJournal;
pub(crate) use due::{current_due_journal, set_due_journal};

mod keepalive;

mod endpoint;

mod host;

mod top;
pub use top::{run_top, trace_to_engine};

/// The one-shot control client (ADR-0079 §2a): `afkd start|stop|restart|fire|force
/// <service>`, sending one operator verb over the same control wire the dashboard uses.
mod control;
pub use control::{run_control, ControlVerb};

/// The `afkd status` read (ADR-0079 §2b): the local snapshot file, or the status document
/// the daemon an `@host[:port]` target names serves over that same control wire.
mod statusclient;
pub use statusclient::{query_status, StatusAnswer};

/// The one-shot `afkd reload` (ADR-0079 §2a amendment): the sixth operator verb, asking a
/// daemon to re-read its own config and reporting — with an exit code — whether it is live.
mod reloadclient;
pub use reloadclient::run_reload;

/// The run-corpus listing (ADR-0079 §2d): which runs a daemon has on disk and how each went,
/// folded off the same reader the tree backfill and the activity seed run on.
mod runs;
pub use runs::{render_runs, RunRow, RunsError, RunsReport, RUNS_LIMIT};

mod runsclient;
pub use runsclient::{query_runs, RunsAnswer};

/// The `afkd @host doctor` read (ADR-0079 §2f): the readiness pass a daemon runs on its own
/// host, against the config it loaded, asked over the control wire. Remote-only — a local
/// `doctor` never comes through here, which is what keeps its output byte-identical.
mod doctorclient;
pub use doctorclient::{query_doctor, DoctorAnswer};

/// The `validate` findings card, composed: the rows and the verdict's inputs, one step before
/// any byte is written — which is also the form a remote `validate` puts on the wire.
mod card;
pub use card::{
    card_rows, checked_files_lines, invalid_verdict, valid_verdict, validate_card, CardRow,
    ValidateCard,
};

/// The `afkd @host validate` read (ADR-0079 §2g): the dry run a reload is not — the daemon
/// re-reads the config on **its own** disk and serves the findings card, applying nothing.
/// Remote-only, like `doctor`: a local `validate` never comes through here.
mod validateclient;
pub use validateclient::{query_validate, ValidateAnswer};

/// The one-shot `afkd queue` (ADR-0079 §2e): the seventh operator verb, reading a daemon's
/// queue lanes off its attach snapshot and setting one lane's width over the control wire —
/// the scripted twin of the dashboard's `+`/`-`.
mod queueclient;
pub use queueclient::run_queue;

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

/// The `.afkd/runs` leaf appended to the **project root** — the anchor-less fallback
/// of [`runs_base`] (ADR-0050 §2/§6b), used only when an explicit `[PATH]` config is
/// loaded with no `$AFKD_HOME`/`$XDG_*`/`$HOME` set at all, so runs stay functional
/// rather than scattering into the CWD. A named peer of `.afkd/worktrees/`
/// ([`afkd_system::WORKTREE_DIR`], ADR-0019), covered by the same `.afkd/` ignore
/// line, and part of that *project*-relative namespace — deliberately **not** shared
/// with the default anchor's [`paths::RUNS_LEAF`], which moved to afkd's data
/// directory with the rest of afkd's own files (ADR-0075). The two spell different
/// roots; giving them one constant is what let them drift together before.
const PROJECT_RUNS_SUBDIR: &str = ".afkd/runs";

/// The `afkd/runs` leaf appended to the **OS temp dir** for a `persist_runs false`
/// service's *ephemeral* per-service scratch base — the pre-ADR-0050 anchor, restored
/// for the opt-out only (see [`ephemeral_scratch_root`]). Deliberately un-dotted and
/// distinct from [`PROJECT_RUNS_SUBDIR`]: nothing under temp is a project tree, so there is no
/// `.afkd/` ignore line to align with.
const TEMP_RUNS_SUBDIR: &str = "afkd/runs";

/// The built-in interval trigger's kind (registered against
/// [`engine::IntervalTrigger`](afkd_engine::trigger::IntervalTrigger) so even
/// the built-in is wired uniformly through the registry — no special case).
const INTERVAL_KIND: &str = "interval";

/// [`INTERVAL_KIND`]'s display noun — the `Trigger` cell's name for a cadence-less
/// interval (with an `every` the label reads `Every {every}`; see
/// [`headless::trigger_label`](crate::headless)).
const INTERVAL_DISPLAY_NAME: &str = "Interval";

/// The built-in `daily` wall-clock trigger's kind (ADR-0016 §2). Core, not a
/// vendor — registered next to [`INTERVAL_KIND`].
const DAILY_KIND: &str = "daily";

/// [`DAILY_KIND`]'s display noun — the stem the `Trigger` cell's `Daily at 02:00` /
/// `Daily ×2` cadences are built on.
const DAILY_DISPLAY_NAME: &str = "Daily";

/// The built-in `hourly` wall-clock trigger's kind (ADR-0016 §2). Core, not a
/// vendor — registered next to [`INTERVAL_KIND`].
const HOURLY_KIND: &str = "hourly";

/// [`HOURLY_KIND`]'s display noun — the stem of the `Trigger` cell's `Hourly at :15` /
/// `Hourly ×2` cadences.
const HOURLY_DISPLAY_NAME: &str = "Hourly";

/// The built-in `monthly` wall-clock trigger's kind (ADR-0048). Core, not a
/// vendor — registered next to [`INTERVAL_KIND`].
const MONTHLY_KIND: &str = "monthly";

/// [`MONTHLY_KIND`]'s display noun — the stem of the `Trigger` cell's `Monthly at 09:15`
/// cadence, which is the widest label the vocabulary emits.
const MONTHLY_DISPLAY_NAME: &str = "Monthly";

/// The built-in `fswatch` filesystem trigger's kind (ADR-0016 §2/§6). Core, not a
/// vendor — registered next to [`INTERVAL_KIND`]. The watch *library* lives only in
/// `afkd-system`; this name matches the engine-native `FsWatch` seam.
const FSWATCH_KIND: &str = "fswatch";

/// [`FSWATCH_KIND`]'s display noun. `fswatch` is a grammar token; the operator reads
/// what the service watches, not the config word.
const FSWATCH_DISPLAY_NAME: &str = "Filesystem";

/// The built-in `webhook` doorbell trigger's kind (ADR-0055): a service that fires when an
/// authenticated inbound request for its secret `id` arrives. Core, not a vendor —
/// registered next to [`INTERVAL_KIND`]. The HTTP *server* lives only in `afkd-system`
/// (over its own accept loop); this name is the engine-native `webhook`.
const WEBHOOK_KIND: &str = "webhook";

/// [`WEBHOOK_KIND`]'s display noun.
const WEBHOOK_DISPLAY_NAME: &str = "Webhook";

/// The built-in `none` trigger's kind: a service with **no native trigger source** that
/// fires **only** on the operator's `t` key (no schedule, no poll). Core, not a vendor —
/// registered next to [`INTERVAL_KIND`]. Its factory sets `built.manual`, which the
/// run-naming layer reads to stamp the on-demand `-m` signal (ADR-0050 §6a).
const NONE_KIND: &str = "none";

/// [`NONE_KIND`]'s display noun. `none` spells the *absence* of a trigger source as a kind
/// name; what the operator does with such a service is press `t`, so the cell says so.
const NONE_DISPLAY_NAME: &str = "Manual";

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
/// `providers` is the registry the build wires against (ADR-0082): every caller passes
/// one explicitly — [`ProviderRegistry::installed_strict`] at a process entry point, or
/// [`ProviderRegistry::builtin`] for a compiled-in-only build — so no build function
/// reads the plugins root itself and a build is never steered by what happens to be
/// installed on the machine the test runs on.
///
/// Returns the non-fatal [`ConfigWarning`]s the load raised (currently deprecated
/// `service`-key spellings) **without emitting them** — the CLI's `validate` surface
/// *cards* them (glyph, `path:line` column alignment, and a verdict/caveat summary),
/// so emitting here too would double-print. Callers that only care whether the config
/// is well-formed can discard the `Ok` value.
pub fn validate(
    path: impl AsRef<Path>,
    providers: &ProviderRegistry,
) -> Result<Vec<ConfigWarning>, ConfigError> {
    let (_services, warnings) = load_and_build(providers, path)?;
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
///
/// `providers` carries the same contract [`validate`]'s does. This surface does **not**
/// report the manifest faults discovery raised: its caller holds them already (they came
/// back from [`ProviderRegistry::installed`]) and splices them ahead of these errors, so
/// reporting them here too would double-card them.
pub fn validate_report(path: impl AsRef<Path>, providers: &ProviderRegistry) -> ValidationReport {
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
    let (errors, worker_warnings) = collect_wiring_errors(providers, &config, path);
    let mut warnings = outcome.warnings;
    warnings.extend(worker_warnings);
    ValidationReport {
        errors,
        warnings,
        stopped_early: false,
        files: outcome.files,
    }
}

/// The whole **local `validate` surface**, discovery included (ADR-0082): find what is
/// installed under this host's config directory, validate the config at `path` against it,
/// and splice the manifest faults ahead of the config's own.
///
/// This exists so the four surfaces that ask the question — the CLI's `validate`, its
/// `doctor` gate, its run-path gate, and the daemon's `validate` **answer** — cannot drift
/// into asking it differently. A local card and an `@host` card are then byte-identical by
/// construction rather than by assertion, which is the same argument
/// [`validate_card`](crate::validate_card) makes one layer up.
///
/// The registry is returned beside the report because the caller usually needs it next:
/// `doctor` builds the graph through it, and the run path hands it to `build_first`. A
/// caller that wants an explicitly compiled-in-only build calls [`validate_report`] with
/// [`ProviderRegistry::builtin`] instead.
pub fn validate_report_installed(path: impl AsRef<Path>) -> (ValidationReport, ProviderRegistry) {
    let (providers, manifest_faults) = ProviderRegistry::installed();
    let mut report = validate_report(path, &providers);
    splice_manifest_faults(&mut report, manifest_faults);
    (report, providers)
}

/// Splice the manifest faults [`ProviderRegistry::installed`] accumulated **ahead** of a
/// [`ValidationReport`]'s own errors (ADR-0082 §9).
///
/// Ahead, because the ordering is the diagnosis: the plugin tier is part of the
/// environment the config is read *in*, so "this manifest is broken" precedes "this config
/// names a kind nobody provides" — the second is very often a consequence of the first.
///
/// Private to the crate: [`validate_report_installed`] is the one caller, which is what
/// makes the ordering one decision rather than four.
pub(crate) fn splice_manifest_faults(report: &mut ValidationReport, faults: Vec<Finding>) {
    if faults.is_empty() {
        return;
    }
    let mut errors = faults;
    errors.append(&mut report.errors);
    report.errors = errors;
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
fn collect_wiring_errors(
    providers: &ProviderRegistry,
    config: &Config,
    path: &Path,
) -> (Vec<Finding>, Vec<ConfigWarning>) {
    let mut errors: Vec<ConfigError> = Vec::new();
    let mut warnings: Vec<ConfigWarning> = Vec::new();
    let agents = resolved_agents(config);
    // A plain, unconfined chokepoint: construction never spawns (ADR-0010).
    let process_groups = ChildProcessGroups::new();

    // The shared worker router is first-`Err` (D4): its one failure is one finding. On
    // success it yields the worker warnings — stamp each with the root config `path`
    // (the vendor crate left `file` empty) so it renders a usable `path:line`.
    match build_worker_router(providers, &agents, &process_groups) {
        Ok((_router, _reqs, worker_warnings)) => warnings.extend(
            worker_warnings
                .into_iter()
                .map(|w| w.with_source_file(path.to_path_buf())),
        ),
        Err(e) => errors.push(e),
    }
    // Every `plugin NAME { … }` block against what is installed (ADR-0082 §1).
    // **Accumulating**, unlike the whole-config sandbox check below: each block is
    // independent, so four bad blocks card as four rather than masking one another.
    errors.extend(validate_plugin_blocks(providers, config));
    // And every `run_plugin NAME VERB { … }` step, accumulating for the same reason
    // (ADR-0082, amending §3). Nothing is spawned: the step is resolved against the
    // carried registry, so `validate` stays hermetic (§8).
    errors.extend(validate_plugin_commands(providers, config));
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
        match build_service_trigger(providers, config, service, &process_groups) {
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
                // ADR-0047's `auto` amendment: an elastic pool only buys throughput
                // behind a **claim-bearing** trigger, where a second copy takes the next
                // unclaimed unit off a shared queue. `provides_thread` is that
                // declaration — set at each factory site and documented as "this trigger
                // claims a unit" — so the warning reads it rather than carrying a second
                // kind→bool table that could silently disagree with it. Non-fatal: a
                // copy behind a scheduler runs its own schedule, which is well-defined,
                // just not what the operator wanted.
                if service.pool == Some(PoolSpec::Auto) && !built.provides_thread {
                    warnings.push(
                        ConfigWarning::AutoInstancesWithoutClaims {
                            service: service.name.clone(),
                            kind: service.trigger.kind.clone(),
                            line: service.line,
                            file: PathBuf::new(),
                        }
                        .with_source_file(path.to_path_buf()),
                    );
                }
            }
            Err(e) => errors.push(e),
        }
        // A lane of **one** serializes every fire on it, so the pool's copies can never
        // fire concurrently — and since the controller never mints against a copy parked at
        // the lane's door, the pool stops there rather than walking to the ceiling: it grows
        // at most the one spare that then waits with nothing to do. A **paused** lane
        // (`parallelism 0`) is the sharper version of the same wedge: no copy fires at all,
        // so a pool bought there is pure waste. Raised outside the
        // trigger match: it is a property of the service and its lane alone, so a service
        // whose trigger failed to build still earns it.
        //
        // Only for a lane of one or a paused one: at `parallelism 3` the extra copies are
        // exactly what the operator bought, and warning would be a lie. An unresolvable
        // lane cannot happen on a validated config — `validate` rejects an undeclared
        // reference — so the defensive `is_none_or` reading is today's behaviour, i.e. warn.
        if service.pool == Some(PoolSpec::Auto) {
            if let Some(queue) = service.queue.as_ref().filter(|lane| {
                config
                    .queues
                    .iter()
                    .find(|q| q.name == lane.name)
                    .is_none_or(|q| q.parallelism <= 1)
            }) {
                warnings.push(
                    ConfigWarning::AutoInstancesOnQueue {
                        service: service.name.clone(),
                        queue: queue.name.clone(),
                        line: service.line,
                        file: PathBuf::new(),
                    }
                    .with_source_file(path.to_path_buf()),
                );
            }
        }
    }

    // Each declared `skills` name neither the compiled-in embed nor an installed plugin
    // carries (ADR-0017 §5, ADR-0082 amendment) — a note, not a fault: only `doctor` may
    // stat the physical roots that could still supply it. Stamped with the root config
    // `path` like the warnings above (the collector, being hermetic, knows no path).
    // Hermetic itself: it reads the lowered config, the compiled-in embed, and the plugin
    // inventory the carried registry already holds — never the filesystem.
    warnings.extend(
        collect_unbundled_skill_warnings(config, &providers.plugin_skill_names())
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
    let provision = providers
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
        service_roster: service_roster(config),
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
        // No lane either: nothing here ever polls, claims or fires, so a claim-bearing
        // trigger has nothing to serialize against.
        queue: None,
    };
    match provision {
        TriggerProvision::Builtin(factory) => {
            factory(&service.trigger.settings, &ctx, process_groups)
        }
        // A plugin-provided kind validates its block against the manifest and constructs
        // its trigger without spawning anything (ADR-0082 §6): the child is started at the
        // first poll of an arming, so `doctor` — which builds through this same path —
        // stays hermetic, and a plugin that cannot run is the *drive*-time fault rather
        // than a config error. Constructing it here and on the run path through one
        // function is what keeps `validate` and the daemon from disagreeing.
        TriggerProvision::Plugin(decl) => {
            factories::plugin_trigger_factory(decl, &service.trigger.settings, &ctx, process_groups)
        }
    }
}

/// The keyless-gate join (ADR-0067): every `@{run:thread}` reference in a worker
/// setting of an agent `service` can actually run, when `service`'s trigger claims no
/// unit (`kind` is one of the seven keyless kinds). Such a reference names a claimed
/// unit that a keyless service does not have, so it is a hard `path:line` fault — one
/// per offending atom.
///
/// The reachable agents come from the same `[init, on_trigger, cleanup]` walk
/// [`crate::reconcile::effective_def`] makes; the reference is detected beside the
/// `@{run:…}` grammar via [`run_ref::mentions_pre_run`], never a raw string scan. The
/// const pass leaves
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
    providers: &ProviderRegistry,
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
        providers,
        &config,
        &process_groups,
        &ActiveRuns::new(),
        // A throwaway registry: this build constructs and drops, so no lane is ever
        // taken (exactly like the throwaway `ActiveRuns` above).
        &QueueRegistry::new(),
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
/// `doctor(config, &ProviderRegistry::builtin()) = load(config)? → build_services(config)? → probe(host)? → report`
/// versus `validate(config, &ProviderRegistry::builtin()) = load(config)? → build_services(config)? → drop`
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
///
/// `providers` carries the same contract [`validate`]'s does; a plugin trigger's declared
/// host requirements reach the probe set through it, read from the manifest as data — the
/// plugin's own executable is never spawned to ask (ADR-0082 §8).
pub fn doctor(
    path: impl AsRef<Path>,
    providers: &ProviderRegistry,
) -> Result<ReadinessReport, ConfigError> {
    // Front-half: construct the config exactly ONCE via the shared `validate` path
    // (`load_and_build`). An invalid config short-circuits here with the structured
    // ConfigError and the host is never probed (ADR-0014 §3). Then walk the built
    // graph, reading each node's stored host-requirement DATA (gathered at build
    // time from the standalone `DeclaresHostNeeds` impls + composed sandbox stacks).
    let (services, _warnings) = load_and_build(providers, path)?;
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
/// carries an empty list (its constructs simply did not implement the trait). A
/// **built-in** trigger (interval, Trello) contributes nothing — its only dependency is
/// the network, out of scope (ADR-0014 §4) — while a **plugin** trigger contributes
/// whatever its manifest declares (ADR-0082), read as data at build time like every
/// other node's.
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
    /// (the default) — the console the `StdioSink` produces, rendered as printable cells.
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
        /// The shared queue registry (`queue NAME`) every built service resolves its
        /// lane out of. Minted here — the single production mint point, exactly as
        /// `active_runs` is — and returned so a **cold reload** builds against the same
        /// one: a second registry would mint a second `heavy`, and the two generations
        /// would run concurrently on what the operator wrote as one lane.
        queues: Arc<QueueRegistry>,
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
    providers: &ProviderRegistry,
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
    // And the queue registry, for the same reason and in the same place: one lane per
    // name for the whole process, boot and every later reload alike.
    let queues = QueueRegistry::new();
    let services = build_services(
        providers,
        config,
        &process_groups,
        &active_runs,
        &queues,
        sink_for,
        reporter,
        format,
    )?;
    // Write each declared lane's width, at the **apply** point rather than inside
    // `build_services`: a build may be for a reload that is later refused, and moving a
    // live lane for one would be a half-applied config. The registry above is minted in
    // this very function, so the hermetic `validate`/`doctor` build sharing this path
    // writes a throwaway.
    queues.apply_parallelism(&config.queues);
    Ok(FirstBuild::Ready {
        process_groups,
        active_runs,
        queues,
        services,
    })
}

// --- ADR-0028 cold reload: the reload build path -----------------------------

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
/// here too, exactly as `process_groups` does — and so does the retained `queues`
/// registry, or a cold reload would mint a second lane per name and let a reloaded
/// service run alongside the very service it declared it must never overlap.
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
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_reload(
    providers: &ProviderRegistry,
    path: impl AsRef<Path>,
    process_groups: &Arc<ChildProcessGroups>,
    active_runs: &Arc<ActiveRuns>,
    queues: &Arc<QueueRegistry>,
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
                providers,
                &config,
                process_groups,
                active_runs,
                queues,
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
            // Unreachable from a loaded config: `validate` resolves every
            // `run_agent` name against the defined agents and stamps the canonical
            // one onto the step, so a miss here means a `Config` built by hand. The
            // interpreter's `unknown agent` fault is the backstop; nothing to
            // register.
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

/// Every declared `skills` name neither the compiled-in embed nor an **installed plugin**
/// carries, as [`ConfigWarning::UnbundledSkill`] notes with an unstamped `file`
/// (ADR-0017 §5, ADR-0082 amendment).
///
/// A name that resolves nowhere is silently dropped at run time — nothing is staged,
/// and the agent improvises without the helper it was configured with — so the static
/// pass says what it can before the run. It **warns** rather than faults because it
/// can only prove a name IS bundled: a physical skills root on the target host may
/// legitimately supply an unbundled one, and rejecting that config would be wrong
/// (`doctor`, which may stat, is the surface that decides). See
/// [`ConfigWarning::UnbundledSkill`].
///
/// `plugin_skills` is every `<plugin>/<skill>` name the installed plugins supply, and a
/// name in it raises no note: with plugins in play the note would otherwise fire on every
/// **correct** plugin-skill name, which trains an operator to ignore it. The inventory is
/// exact, so a name whose plugin is not installed still warns, and so does a leaf the
/// installed plugin does not carry — a typo in either half is caught, and `doctor` still
/// fails both.
///
/// **Pure — and the signature is the guarantee.** It takes no [`FileSystem`] and no
/// root, so it *cannot* stat: `validate` stays config-only however this evolves. The
/// plugin inventory is data **already in hand** — discovery walked the plugins root when
/// the registry was built, exactly as `validate` reads its kinds from it today.
///
/// Two sources, because either can carry the typo:
/// - each `agent` definition's own `skills`, located at the agent's header line;
/// - each call-site `run_agent … { worker { skills … } }` override
///   ([`AgentOverride::skills`]), over the same reachability set
///   [`retuning_calls`] walks (all three service bodies and every workflow,
///   descending nested bodies). No [`Step`] carries a source line, so a call-site
///   note is located at the enclosing `service`/`workflow` header and its wording
///   says it came from an override.
fn collect_unbundled_skill_warnings(
    config: &Config,
    plugin_skills: &[String],
) -> Vec<ConfigWarning> {
    let mut warnings: Vec<ConfigWarning> = Vec::new();
    let mut push = |agent: &str, skill: &str, origin: SkillOrigin, line: usize| {
        if is_bundled_skill(skill) || plugin_skills.iter().any(|name| name == skill) {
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
#[allow(clippy::too_many_arguments)]
fn build_services(
    providers: &ProviderRegistry,
    config: &Config,
    process_groups: &Arc<ChildProcessGroups>,
    active_runs: &Arc<ActiveRuns>,
    queues: &Arc<QueueRegistry>,
    sink_for: Option<SinkFor>,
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
        sink_for,
        reporter,
        format,
    )
}

/// [`build_services`] with a selector: `only` names the single service to build (an
/// `instances auto` mint's copy), `None` builds them all.
///
/// The one thing the selector narrows is **which** services are built — so a mint does
/// not re-run every *other* service's trigger factory (a `webhook` re-registering its id
/// against the shared bind registry, an `fswatch` re-opening its watches). What each
/// build *knows* is not narrowed: `config` stays the config of record, so the
/// config-wide facts every `build_service` derives from the service list — the service
/// roster the Trello park-owner gate tests a marker against, and the `[name]` console
/// column's width — still see the whole daemon. A copy built against a config holding
/// only itself cannot tell a sibling's parked card from an abandoned one, and pads its
/// label to its own name instead of the daemon's.
///
/// A selector matching nothing builds nothing (`Ok(vec![])`); it is the caller's to
/// refuse.
#[allow(clippy::too_many_arguments)]
fn build_selected(
    providers: &ProviderRegistry,
    config: &Config,
    only: Option<&str>,
    process_groups: &Arc<ChildProcessGroups>,
    active_runs: &Arc<ActiveRuns>,
    queues: &Arc<QueueRegistry>,
    sink_for: Option<SinkFor>,
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
    format: LogFormat,
) -> Result<Vec<SupervisedService>, ConfigError> {
    let agents = resolved_agents(config);
    // The router is shared by every service; its providers' host requirements are
    // therefore config-wide and stamped onto each built service node (ADR-0014 §7).
    // The worker warnings it also computes (an unrecognized `model`) are **dropped**
    // here on purpose: they are surfaced from the up-front `validate_report`, and this
    // construct path has no root config path to stamp them with — re-surfacing them
    // would double-emit on run/doctor. The library `validate()`/`doctor()` therefore do
    // not carry the worker warning; the CLI surfaces are the contract.
    let (router, worker_requirements, _worker_warnings) =
        build_worker_router(providers, &agents, process_groups)?;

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

    // The same `plugin` block check `validate` cards, on the **run** path (ADR-0082 §1),
    // so a config the surface refuses can never be the one the daemon comes up on.
    if let Some(err) = validate_plugin_blocks(providers, config).into_iter().next() {
        return Err(err);
    }
    // And the same for every `run_plugin` step (ADR-0082, amending §3): this is the seam
    // `run` and `doctor` share, so an uninstalled plugin or an undeclared verb refuses the
    // config here rather than becoming a fault at the step's first fire.
    if let Some(err) = validate_plugin_commands(providers, config)
        .into_iter()
        .next()
    {
        return Err(err);
    }

    let name_width = name_width(config);

    // The real filesystem the per-service build reads skill manifests through
    // (ADR-0044): constructed once and shared, mirroring how the engine's resolution
    // takes a `&dyn FileSystem`. Read-only at build time — no staging, no mutation —
    // so the ADR-0010 hermeticity contract holds.
    let fs = afkd_system::RealFileSystem::new();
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
    for service in config
        .services
        .iter()
        .filter(|s| only.is_none_or(|n| s.name == n))
    {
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
    /// The shared `queue NAME` registry each built service resolves its lane out of
    /// (the **same** `Arc` across boot and every cold reload, minted by `build_first`).
    /// Keyed on the resolved canonical name `validate` stamped onto the service, so a
    /// bare cross-namespace reference and its qualified spelling get the same slot. A
    /// throwaway on the hermetic `validate`/`doctor` build, where nothing fires.
    queues: &'a Arc<QueueRegistry>,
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

/// The width the `[service-name]` console labels align to: the longest service name
/// across the **whole** config, so every per-service prefix pads its closing bracket to
/// the same column (message text starts in a fixed column regardless of name length). A
/// plain `usize` carried as data — no global state in the engine. Computed off the
/// config of record even when only one service is being built ([`build_selected`]), so a
/// pool's minted copy lines up with the siblings it was minted beside.
fn name_width(config: &Config) -> usize {
    config
        .services
        .iter()
        .map(|s| s.name.len())
        .max()
        .unwrap_or(0)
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
        queues,
        fs,
        name_width,
        sink_for,
        reporter,
        format,
        stamp_clock,
    } = shared;
    let kind = service.trigger.kind.clone();
    let provision = providers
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
        // `StdioSink` (which renders the line printable). The base sink is then wrapped with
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

    // The service's mutual-exclusion lane, resolved BEFORE the trigger is built: the
    // engine is handed the lane, never a name. `validate` stamped the **canonical
    // qualified** name, so a bare cross-namespace reference and its qualified spelling
    // are the same string and therefore the same `Arc`; and because the registry is the
    // retained one, a cold reload re-derives that same slot rather than minting a rival
    // lane. The registry is keyed on the name ALONE, so two lane-mates at different
    // levels still share one slot — the level rides beside it on this service's own
    // `Lane`. That `Lane` rides the ctx into the claim-bearing trigger factories below
    // (which take the lane above their poll, at this level) and the `SupervisedService`
    // at the end (which gates every runner entry on it).
    let queue = service
        .queue
        .as_ref()
        .map(|lane| Lane::new(queues.slot(&lane.name), lane.priority));

    let ctx = ServiceCtx {
        root: service.root.clone(),
        scratch_root: scratch_root(config, service),
        service_name: service.name.clone(),
        service_roster: service_roster(config),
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
        // The lane resolved just above, for the claim-bearing triggers that must hold it
        // across their poll and claim rather than only across the fire beneath them.
        queue: queue.clone(),
    };
    // The run path ignores `built.warnings` (a `monthly` overshoot, ADR-0048): the
    // overshoot is surfaced up-front by `validate_report`, so re-emitting it on run/
    // doctor would double-print — the same documented drop `build_services` applies to
    // the worker warnings.
    let built = match provision {
        TriggerProvision::Builtin(factory) => {
            factory(&service.trigger.settings, &ctx, process_groups)?
        }
        // The same two arms `build_service_trigger` takes, so `validate`'s accumulating
        // pass and the run path construct a plugin kind identically.
        TriggerProvision::Plugin(decl) => factories::plugin_trigger_factory(
            decl,
            &service.trigger.settings,
            &ctx,
            process_groups,
        )?,
    };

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
    // A **plugin** trigger's own declarations join them (ADR-0082): a built-in trigger
    // needs nothing but the network, but an out-of-tree one names an executable in its
    // manifest, and `doctor` would otherwise stay silent about the one dependency the
    // operator cannot see in the binary. Read from the registry as declared data, exactly
    // as the worker path reads its factory's — the wiring names no plugin and no kind.
    if let Some(decl) = providers.plugin_trigger(&kind) {
        for req in &decl.requires {
            if !host_requirements.contains(req) {
                host_requirements.push(req.clone());
            }
        }
    }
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
    let skill_prep = skill_prep_for(service, providers);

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
            // The two physical roots COINCIDE when the service's `work_dir` is afkd's
            // config directory (both resolve to `<config dir>/skills`) — a layout the
            // shipped default config itself produces.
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
    // Inject the `run_plugin` dispatch seam (ADR-0082, amending §3), beside the skill
    // config and for the same reason: the plugins root is the wiring's knowledge, not the
    // engine's. A config that writes no `run_plugin` never reaches it — the adapter
    // spawns nothing until a resolved step actually fires.
    .with_plugin_commands(Arc::new(plugincommand::PluginCommandAdapter::new(
        providers,
        Arc::clone(process_groups),
    )))
    // Honour the service's `persist_runs` opt-out (default `true`): with `false`, a
    // successful keyless fire deletes its own run dir at teardown, keeping a faulted one.
    // A run-time-teardown concern that lives only on the runner (unrelated to the
    // `SupervisedService.autostart` boot flag).
    .with_persist_runs(service.persist_runs)
    // …and, for that same opt-out, move its LIVE scratch off the persistent tree
    // entirely: an opted-out keyless service mints each run under the OS temp dir, so
    // `<state dir>/runs/<service>/` is never created for it (a faulted run is relocated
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
        // The per-service run-fault policy: carried onto the recipe so the retained
        // `ReportingRunner` stops the service on its first faulted fire. Unlike
        // `autostart` it outlives boot — a re-armed service still carries it.
        stop_on_error: service.stop_on_error,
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
        // The service's mutual-exclusion lane (resolved above the ctx, so the trigger
        // factories get the same `Arc`): every **fire** is gated on it, while
        // `init`/`cleanup` pass through un-gated. For a claim-bearing trigger the lane is
        // already in hand by then, and the acquire beneath is the re-entrant no-op.
        queue,
    })
}

/// Desugar the service-level `sandbox NAME` property (ADR-0015 §2) for one lifecycle
/// body: `None` ⇒ the body unchanged (byte-for-byte today's service); `Some(name)` ⇒
/// the body wrapped in a single **outermost** `in_sandbox NAME`, unless the body is
/// empty, in which case there is nothing to confine and it stays empty. This is the one
/// place the property becomes runtime confinement — at construction — so nothing
/// downstream learns a new concept: `init`, `run`, and `cleanup` each pass through
/// here identically, and because the result is a genuine [`Step::InSandbox`], the
/// interpreter's existing confinement-stack push handles it and it composes via the
/// meet with any inner `in_sandbox` (the property is the outermost scope, so nesting
/// still only narrows — never widens).
fn wrap_service_sandbox(sandbox: &Option<String>, body: &[Step]) -> Vec<Step> {
    match sandbox {
        None => body.to_vec(),
        // Wrapping zero steps confines nothing, and it is not free: the interpreter
        // enters and leaves a scope nothing spawns in, narrating an `[sbox]` pair into
        // a `run.log` and opening a `sandbox` node into a `trace.jsonl` — a whole run
        // dir recording no step. An empty body stays empty, so the `run_body` guard
        // (`ServiceRunner::run_body`) sees it as empty and mints no run at all.
        Some(_) if body.is_empty() => Vec::new(),
        Some(name) => vec![Step::InSandbox {
            name: name.clone(),
            body: body.to_vec(),
        }],
    }
}

/// The central base every service's run tree hangs under, before the per-service
/// segment (ADR-0050 §2/§6b). A pure seam — the env read (`paths::state_dir()`) lives
/// in [`scratch_root`], so this stays deterministically testable:
/// 1. An explicit `runs_dir "<path>"` directive wins, used **verbatim** (already
///    const-substituted, so `@{HOME}` is resolved) — every service's runs relocate
///    wholesale under it.
/// 2. Otherwise afkd's state directory's `runs` (the default, ADR-0075 corrected):
///    runs collect under one central `<state dir>/runs/` instead of scattering across
///    each service's `work_dir`.
/// 3. With **no** anchor at all (an explicit `[PATH]` config with `$AFKD_HOME`,
///    `$XDG_STATE_HOME` and `$HOME` all unset — never hit on the default-config path,
///    which faults `HomeUnset` first), fall back to the project-relative
///    `service_root/.afkd/runs` (ADR-0019) so runs stay functional.
fn runs_base(config: &Config, state: Option<&Path>, service_root: &Path) -> PathBuf {
    if let Some(setting) = &config.runs_dir {
        PathBuf::from(&setting.value)
    } else if let Some(state) = state {
        state.join(paths::RUNS_LEAF)
    } else {
        service_root.join(PROJECT_RUNS_SUBDIR)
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
    runs_base(config, paths::state_dir().as_deref(), &service.root)
        .join(name_segment(&service.name))
}

/// Every service this daemon runs, as a claim-bearing trigger needs to see them: the
/// **fully-qualified** names with their instance suffixes stripped
/// ([`afkd_config::instance_base`], the repo's one read-side naming rule), de-duplicated
/// and in config order — so a pool's base and its copies collapse to the one service they
/// are (ADR-0047 decision #8).
///
/// The roster answers exactly one question, for exactly one caller: a Trello park owner
/// marker naming a service *absent* from it is orphaned — renamed, deleted, or moved to
/// another config — and its card falls free to whoever can take it, rather than being
/// stranded forever waiting on a service that will never poll again.
fn service_roster(config: &Config) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for service in &config.services {
        let base = instance_base(&service.name).unwrap_or(&service.name);
        if !names.iter().any(|n| n == base) {
            names.push(base.to_string());
        }
    }
    names
}

/// The **ephemeral** per-service scratch base a `persist_runs false` service's keyless
/// runs are minted under: `<temp>/afkd/runs/<service>` — the pre-ADR-0050 anchor, so an
/// opted-out service's live scratch rides the temp dir's tmpfs and `<state dir>/runs/`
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
/// 2. `<config dir>/skills` — the user's tier, machine-local, where the config dir is
///    [`paths::config_dir`]'s (`~/.config/afkd` by default; ADR-0075). The
///    bootstrap does **not** create it (ADR-0062 §13) — it exists only once the user
///    (or `afkd unpack-skills`) puts something there, and an absent root is simply
///    skipped, exactly like root 1. Overrides dropped here win over the bundled
///    default. Omitted if no anchor is set at all.
///
/// Beneath the two, a **third physical tier**: each installed plugin's own `skills`
/// directory, paired with the plugin's name (ADR-0082 amendment), so a config reaches a
/// plugin-supplied skill as `<plugin>/<skill>` — `inbox/triage`, or
/// `@examples/web-ui/board-tour` for a scoped plugin. It sits **below** the two roots
/// above, so an operator dropping `<config dir>/skills/inbox/triage` shadows the plugin's
/// copy, and **above** the embed, because an installed plugin is the operator's choice
/// while the embed is afkd's default. The pairs come from the carried
/// [`ProviderRegistry`], never a fresh walk.
///
/// Beneath all three, the compiled-in bundled skills are attached as the
/// **lowest-precedence virtual root** (ADR-0062 amendment):
/// [`bootstrap::embedded_skills`] is consulted only after the physical roots miss, so an
/// override always shadows a bundled skill, and a resolved bundled skill is extracted from
/// the embed into scratch (no persistent `skills_system` tier).
///
/// The staging-subdir map reads each provider's standalone declaration (the
/// ADR-0014 pattern): the claude provider declares a scratch-relative plugin dir
/// ([`afkd_claude::skill_staging_subdir`]) and the codex provider its
/// scratch-relative config home ([`afkd_codex::skill_staging_subdir`]); a worker kind
/// with no skills concept declares nothing, so its agents' skill staging is a no-op
/// (which is exactly why a registered kind must appear here). The app is the one
/// place that names a vendor declaration, exactly as it is the one place that names
/// a vendor provider. The engine stages each resolved skill flat under
/// `<scratch>/<staging-subdir>/skills/<flat>` — never under `working_dir` or
/// `.claude/` (ADR-0019 §2/§5).
fn skill_prep_for(
    service: &Service,
    providers: &ProviderRegistry,
) -> afkd_engine::skills::SkillPrep {
    let mut roots: Vec<PathBuf> = vec![service.root.join(PROJECT_SKILLS_SUBDIR)];
    if let Some(config_dir) = paths::config_dir() {
        // Root 2 (user tier): precedence project → user, so a project-local skill
        // shadows a user one. Anchor-derived, so omitted with no anchor.
        roots.push(config_dir.join(SKILLS_SUBDIR_LEAF));
    }
    let mut staging_subdirs: HashMap<String, PathBuf> = HashMap::new();
    // The vendor providers' skill-staging declarations (ADR-0017 Revision §2): the
    // claude provider declares its scratch-relative plugin subdir and the codex
    // provider its scratch-relative config home (whose `skills/` is codex's own
    // discovery root); a kind that declares none is simply absent.
    staging_subdirs.insert(
        afkd_claude::WORKER_KIND.to_string(),
        afkd_claude::skill_staging_subdir().to_path_buf(),
    );
    staging_subdirs.insert(
        afkd_codex::WORKER_KIND.to_string(),
        afkd_codex::skill_staging_subdir().to_path_buf(),
    );
    // Attach the compiled-in bundled skills as the lowest-precedence virtual root
    // (ADR-0062 amendment): the app owns `include_dir!`, the engine stays embed-blind.
    // Between the two, the installed plugins' own `skills` directories (ADR-0082
    // amendment): the app owns the plugins root, the engine only learns that a name's
    // first segment maps to a directory.
    afkd_engine::skills::SkillPrep::new(roots, staging_subdirs)
        .with_plugin_roots(providers.plugin_skill_roots())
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
pub(crate) fn confinable_stacks(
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

/// A held single-instance lock: an advisory exclusive `flock` on the run-lock file
/// `~/.local/state/afkd/lock`, released when this guard is dropped (or the
/// process exits and its fds close — so a crash releases it too). The file also
/// carries the holder's **pid**, written on acquire, so a rival's refusal and
/// `afkd status` can name the running process.
///
/// The lock keys on afkd's **state directory** (ADR-0059, per the operator's choice;
/// ADR-0075): only one `afkd` supervises a given `~/.local/state/afkd` at a time,
/// whatever config it loads, so a second `afkd` on that directory refuses. It guards
/// the headless daemon path in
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
    /// Another `afkd` already holds the run-lock — a supervisor is already running on
    /// this state directory. Carries the lock path and the holder's pid (if it could
    /// be read) for the operator message.
    AlreadyRunning {
        /// The run-lock path the rival holds.
        path: PathBuf,
        /// The holder's pid, read from the lock file (`None` if unreadable/blank).
        pid: Option<u32>,
    },
    /// No anchor is set (neither `$AFKD_HOME`, nor `$XDG_STATE_HOME`, nor `$HOME`), so
    /// afkd's state directory — and with it the run-lock path — cannot be formed.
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
                    "another afkd is already running on this state directory{who} \
                     (lock held on {}); stop it first",
                    path.display()
                )
            }
            InstanceLockError::HomeUnset => {
                write!(f, "{} to lock", paths::anchor_unset(paths::Family::State))
            }
            InstanceLockError::Io(err) => {
                write!(f, "could not acquire the single-instance lock: {err}")
            }
        }
    }
}

impl std::error::Error for InstanceLockError {}

/// Acquire the single-instance run-lock (ADR-0058/0059). Locks
/// `~/.local/state/afkd/lock` with an advisory `flock` held for the process lifetime, and
/// writes this process's pid into it. A crash releases the `flock` (the kernel
/// closes the fd), so there is nothing to clean up on the next start; the stale pid
/// bytes are harmless (the `flock`, not the bytes, is the source of truth).
///
/// Returns the held [`InstanceLock`] (keep it alive for the whole run), or
/// [`InstanceLockError::AlreadyRunning`] — carrying the running pid — when another
/// `afkd` holds it.
pub fn acquire_instance_lock() -> Result<InstanceLock, InstanceLockError> {
    let state = paths::state_dir().ok_or(InstanceLockError::HomeUnset)?;
    acquire_instance_lock_at(&state)
}

/// The env-free core of [`acquire_instance_lock`]: lock `<state dir>/lock`. Split so
/// the lock semantics are unit-testable against a temp directory without mutating the
/// process environment. Its `create_dir_all` is also what brings afkd's state
/// directory into existence before the socket binds and the first `status.json` lands
/// (ADR-0075) — nothing else creates that family.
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

/// The pid of the `afkd` currently supervising this state directory, or `None` if none is
/// running (ADR-0059) — the liveness probe `afkd status` uses. Opens the run-lock
/// **non-destructively** and tries the `flock`: if it acquires (then immediately
/// releases), no daemon holds it → `None`; if it would block, a daemon is live →
/// `Some(pid)` read from the file. A missing lock file / unset home is also `None`.
pub fn running_instance_pid() -> Option<u32> {
    running_instance_pid_at(&paths::state_dir()?)
}

/// The env-free core of [`running_instance_pid`]: probe `<state dir>/lock`.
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

/// The status-snapshot path, `~/.local/state/afkd/status.json` (ADR-0059/0075).
pub fn status_file_path() -> Result<PathBuf, DefaultConfigPathError> {
    Ok(state_dir_or_unset()?.join(paths::STATUS_FILENAME))
}

/// The claim-journal path, `~/.local/state/afkd/claims.json` (ADR-0059/0075).
pub(crate) fn claim_journal_path() -> Result<PathBuf, DefaultConfigPathError> {
    Ok(state_dir_or_unset()?.join(paths::CLAIM_JOURNAL_FILENAME))
}

/// The due-journal path, `~/.local/state/afkd/due.json` — the `catch_up` next-due record
/// (ADR-0059/0075's state family, ADR-0016 §5 as amended).
pub(crate) fn due_journal_path() -> Result<PathBuf, DefaultConfigPathError> {
    Ok(state_dir_or_unset()?.join(paths::DUE_JOURNAL_FILENAME))
}

/// The codex session-map path, `~/.local/state/afkd/codex-sessions.json` (ADR-0067) —
/// the codex worker's key → conversation-id map, resolved by its factory.
pub(crate) fn codex_sessions_path() -> Result<PathBuf, DefaultConfigPathError> {
    Ok(state_dir_or_unset()?.join(paths::CODEX_SESSIONS_FILENAME))
}

/// The control-socket path, `~/.local/state/afkd/sock` (ADR-0060 §4, amended by
/// ADR-0075). `pub` so the `afkd top` client card can resolve the same default local
/// endpoint the daemon binds.
pub fn socket_path() -> Result<PathBuf, DefaultConfigPathError> {
    Ok(state_dir_or_unset()?.join(paths::SOCKET_FILENAME))
}

/// afkd's state directory, or the structured `HomeUnset` fault naming it — the shared
/// `.ok_or(…)` the four state-file resolvers above would otherwise each repeat.
fn state_dir_or_unset() -> Result<PathBuf, DefaultConfigPathError> {
    paths::state_dir().ok_or(DefaultConfigPathError::HomeUnset {
        family: paths::Family::State,
    })
}

/// Repo-wide proptest sample count: every `proptest!` block in this crate draws this
/// many cases, four times proptest's stock 256. `PROPTEST_CASES` overrides it — the
/// `proptest!` macro passes its config expression through
/// [`proptest::test_runner::contextualize_config`], which reads the environment last —
/// so a deep-fuzz CI job can dial it up without touching the source.
#[cfg(test)]
pub(crate) const DEFAULT_PROPTEST_CASES: u32 = 1024;

// The surface-parity guardrails (see the module docs): peek↔tree label parity and
// backfill↔live tree parity over one shared adversarial fixture. A sibling test module
// because it is the specification of a cross-surface invariant, not of this file.
#[cfg(test)]
mod parity;

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_config::{MemoryLoader, QueuePriority};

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
            disposition: Disposition::Standalone(&["monthly", "monthly", "monthly"]),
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
            // The two managed services are declared before the `none` controller
            // that drives them by name (`afkd_stop`/`afkd_start`/…, and `afkd_queue`
            // for the lane they share), so the kinds below read
            // `interval, interval, none` — the lesson defines every name above its
            // first use.
            file: "gallery/23-service-control.conf",
            disposition: Disposition::Standalone(&["interval", "interval", "none"]),
        },
        ExpectedConfig {
            file: "gallery/24-constants.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            // Three `interval` copies from the fixed `instances 3` block, plus the
            // `instances auto` pool's base — whose copies are minted at run time, so
            // load-time yields the base alone. The names are pinned by
            // `the_instances_gallery_expands_to_the_documented_names`.
            file: "gallery/25-service-instances.conf",
            disposition: Disposition::Standalone(&["interval", "interval", "interval", "trello"]),
        },
        ExpectedConfig {
            file: "gallery/26-file-guards.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/27-config-reload.conf",
            disposition: Disposition::Standalone(&["fswatch"]),
        },
        ExpectedConfig {
            // The lesson declares no service of its own: both come from the
            // `conf.d/` fragments its one patterned `include` expands, and the kinds
            // below are therefore in **expansion** order — `10-backup.conf` before
            // `20-report.conf`, byte-wise on the entry name. The fragments live one
            // level down, so `discover_shipped_configs` (which walks `examples/` and
            // `examples/gallery/` only) never sees them; this load covers them
            // transitively, which is stronger than a `Fragment` row would be.
            file: "gallery/28-drop-in-directory.conf",
            disposition: Disposition::Standalone(&["daily", "interval"]),
        },
        ExpectedConfig {
            file: "gallery/29-queue-priority.conf",
            disposition: Disposition::Standalone(&["interval", "fswatch", "none"]),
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
                // A `run_plugin` is an action leaf like `run_cmd`: it dispatches a verb
                // to a plugin, so a body whose only step is one is not empty.
                | Step::RunPlugin { .. }
                | Step::Sleep { .. }
                | Step::Break { .. }
                // `afkd_quit` is a terminal action leaf: `afkd_selfrestart`'s
                // body is this step alone, and it must count as a non-empty action set
                // (ADR-0049).
                | Step::AfkdQuit { .. }
                // `afkd_reload` is a terminal action leaf too: a service whose only body
                // step reloads the config still has a non-empty action set (ADR-0028).
                | Step::AfkdReload { .. }
                // And `afkd_queue`: a service whose only body step sets a lane's width
                // still has a non-empty action set (ADR-0052 §11).
                | Step::AfkdQueue { .. }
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
    fn the_instances_gallery_expands_to_the_documented_names() {
        // The shipped `instances` example must read the *shifted* scheme, not the
        // retired `_0`-suffixed one — the manifest above pins the count and the trigger
        // kinds, this pins the names. Both halves of the key are exercised: the fixed
        // count expands to base + suffixed copies at load, and the `instances auto` pool
        // yields its base **alone** (its copies are minted while the daemon runs).
        let config = load(format!("{EXAMPLES_ROOT}/gallery/25-service-instances.conf"))
            .expect("the gallery example parses");
        let names: Vec<&str> = config.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "shard_worker",
                "shard_worker+1",
                "shard_worker+2",
                "card_worker",
            ],
        );
        assert!(
            !names.iter().any(|n| n.ends_with("+0")),
            "no minted copy is ever named `+0`: {names:?}",
        );
        // The pool base is the one service that carries a `pool`, and it carries
        // `AFKD_INSTANCE` without `AFKD_INSTANCE_COUNT`.
        let base = config
            .services
            .iter()
            .find(|s| s.name == "card_worker")
            .expect("the pool base");
        assert_eq!(base.pool, Some(PoolSpec::Auto));
        let env = |svc: &afkd_config::Service, key: &str| svc.env.iter().any(|b| b.name == key);
        assert!(env(base, "AFKD_INSTANCE"));
        assert!(!env(base, "AFKD_INSTANCE_COUNT"));
        // …and the fixed copies carry both, `pool` on none of them.
        for svc in config.services.iter().filter(|s| s.name != "card_worker") {
            assert_eq!(svc.pool, None, "{}", svc.name);
            assert!(env(svc, "AFKD_INSTANCE") && env(svc, "AFKD_INSTANCE_COUNT"));
        }
    }

    #[test]
    fn every_shipped_example_config_is_a_tested_contract() {
        // One authoritative, data-driven guard over EVERY config we ship under
        // `examples/`. It subsumes the former per-file example/gallery validation
        // tests (afkd.conf, the lifecycle gallery, the gitea gallery) by asserting
        // a strict superset for those files — load + validate + per-service trigger
        // kind — without leaving duplicated, drifting assertions. Hermetic: it only
        // reads in-repo files via CARGO_MANIFEST_DIR and constructs/drops config
        // models; `load`/`validate` do no network, no spawn, no afkd-directory reads,
        // no filesystem mutation.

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
                    validate(&path, &ProviderRegistry::builtin())
                        .unwrap_or_else(|e| panic!("{} validates: {e:?}", entry.file));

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
                    validate(&path, &ProviderRegistry::builtin())
                        .unwrap_or_else(|e| panic!("{} validates: {e:?}", entry.file));
                    assert!(
                        config.services.is_empty(),
                        "{} is a reference dump but declares services",
                        entry.file
                    );
                }
            }
        }
    }

    /// The six reference shapes the define-before-use guard recognizes.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum RefShape {
        RunAgent,
        RunWorkflow,
        InSandbox,
        /// The whole-service `sandbox NAME` **property** — an indented two-token
        /// line, as opposed to the flush-left `sandbox NAME { … }` definition.
        SandboxProperty,
        /// `afkd_stop`/`afkd_start`/`afkd_restart`/`afkd_trigger NAME`.
        ServiceControl,
        /// The whole-service `queue NAME { priority … }?` **property** — indented, as
        /// opposed to the flush-left bodyless `queue NAME` declaration.
        QueueProperty,
    }

    impl RefShape {
        const ALL: &'static [RefShape] = &[
            RefShape::RunAgent,
            RefShape::RunWorkflow,
            RefShape::InSandbox,
            RefShape::SandboxProperty,
            RefShape::ServiceControl,
            RefShape::QueueProperty,
        ];

        fn label(self) -> &'static str {
            match self {
                RefShape::RunAgent => "run_agent NAME",
                RefShape::RunWorkflow => "run_workflow NAME",
                RefShape::InSandbox => "in_sandbox NAME",
                RefShape::SandboxProperty => "a service's `sandbox NAME` property",
                RefShape::ServiceControl => "afkd_stop/start/restart/trigger NAME",
                RefShape::QueueProperty => "a service's `queue NAME` property",
            }
        }
    }

    /// Cut `line` at the first `#` that is not inside a `"…"` string, so a trailing
    /// comment never reads as config. Load-bearing rather than decorative:
    /// `gallery/06-sandbox.conf`'s `sandbox  repo-only   # sugar: wraps
    /// init/run/cleanup in in_sandbox` would otherwise report an `in_sandbox`
    /// reference from inside its own explanation.
    fn strip_comment(line: &str) -> &str {
        let mut in_string = false;
        for (index, ch) in line.char_indices() {
            match ch {
                '"' => in_string = !in_string,
                '#' if !in_string => return &line[..index],
                _ => {}
            }
        }
        line
    }

    /// The config text of `source` as `(1-based line number, code)` pairs: comments
    /// stripped, and every line of a `"""…"""` block string dropped entirely — an
    /// agent prompt is prose and must never be mistaken for config. A line whose
    /// `"""` count is **odd** opens or closes such a block and contributes nothing;
    /// a single-line `prompt """…"""` has an even count and is scanned, which is
    /// harmless (no shipped prompt contains a reference keyword) and far cheaper
    /// than a character-level block-string scanner.
    fn config_code_lines(source: &str) -> Vec<(usize, &str)> {
        let mut inside_block_string = false;
        let mut code = Vec::new();
        for (index, line) in source.lines().enumerate() {
            if line.matches("\"\"\"").count() % 2 == 1 {
                inside_block_string = !inside_block_string;
                continue;
            }
            if !inside_block_string {
                code.push((index + 1, strip_comment(line)));
            }
        }
        code
    }

    /// The name a flush-left `agent|workflow|sandbox|service NAME {` — or
    /// `queue NAME [{ … }]` — line defines, if the line is one. Flush-left is exactly
    /// what separates the `sandbox repo-only { … }` **definition** from the indented
    /// whole-service `sandbox repo-only` **property**, and the same for `queue`.
    fn definition(code: &str) -> Option<&str> {
        if code.starts_with(char::is_whitespace) {
            return None;
        }
        let mut tokens = code.split_whitespace();
        let kind = tokens.next()?;
        // The one definition kind whose block is **optional**: `queue NAME` on its own
        // line, or `queue NAME { parallelism N }`. The brace-requiring path below would
        // return `None` for the bodyless spelling.
        if kind == "queue" {
            let name = tokens.next()?;
            let (name, glued) = match name.split_once('{') {
                Some((name, _)) => (name, true),
                None => (name, false),
            };
            if name.is_empty() {
                return None;
            }
            return (glued || matches!(tokens.next(), None | Some("{"))).then_some(name);
        }
        if !matches!(kind, "agent" | "workflow" | "sandbox" | "service") {
            return None;
        }
        let name = tokens.next()?;
        match name.strip_suffix('{') {
            // `agent coder{` — the brace glued to the name.
            Some(name) => (!name.is_empty()).then_some(name),
            None => (tokens.next() == Some("{")).then_some(name),
        }
    }

    /// Every name `code` references, with the shape it was written in.
    fn references(code: &str) -> Vec<(RefShape, &str)> {
        let tokens: Vec<&str> = code.split_whitespace().collect();
        // The whole-service property: an indented line whose only tokens are
        // `sandbox` and the policy name. `split_whitespace` absorbs the run of
        // spaces `06-sandbox.conf` writes it with.
        if code.starts_with(char::is_whitespace) && tokens.len() == 2 && tokens[0] == "sandbox" {
            return vec![(RefShape::SandboxProperty, tokens[1])];
        }
        // The whole-service `queue NAME` property: an indented line whose FIRST token is
        // `queue`, with the lane name second. Unlike `sandbox`, the line may carry an
        // optional same-line `{ priority … }` bag, so the token count is not pinned — the
        // name is simply the second token, brace-trimmed.
        if code.starts_with(char::is_whitespace) && tokens.first() == Some(&"queue") {
            if let Some(name) = tokens.get(1).map(|t| t.trim_matches(['{', '}'])) {
                if !name.is_empty() {
                    return vec![(RefShape::QueueProperty, name)];
                }
            }
        }
        let mut found = Vec::new();
        for pair in tokens.windows(2) {
            let shape = match pair[0] {
                "run_agent" => RefShape::RunAgent,
                "run_workflow" => RefShape::RunWorkflow,
                "in_sandbox" => RefShape::InSandbox,
                "afkd_stop" | "afkd_start" | "afkd_restart" | "afkd_trigger" => {
                    RefShape::ServiceControl
                }
                _ => continue,
            };
            // `run_agent coder {` and `run { run_workflow ship_task }` both put the
            // brace in its own token, but trim either side defensively — a name can
            // carry neither.
            let name = pair[1].trim_matches(['{', '}']);
            // `afkd_stop self` names the running service, not a declaration.
            if !name.is_empty() && name != "self" {
                found.push((shape, name));
            }
        }
        found
    }

    /// What [`scan_define_before_use`] found in one config's source text.
    #[derive(Default)]
    struct DefineBeforeUse {
        /// One `(reference line, name, definition line)` per reference that names
        /// something declared *lower* in the same source.
        violations: Vec<(usize, String, usize)>,
        /// How many references of each shape resolved to a name this source defines,
        /// in [`RefShape::ALL`] order.
        resolved: Vec<(RefShape, usize)>,
    }

    /// Scan one config source for references that precede their definition. Lines are
    /// 1-based within `source`, so a caller scanning a fence body adds the fence's own
    /// offset to report a file line.
    ///
    /// A reference to a name `source` does **not** define is ignored: it came in
    /// through an `include`, and cross-file order is the `include` directive's job.
    fn scan_define_before_use(source: &str) -> DefineBeforeUse {
        let code = config_code_lines(source);

        // Keep the FIRST line a name is defined at; a definition line can never also
        // match a reference shape, so the two passes need no interlock.
        let mut defined: std::collections::BTreeMap<&str, usize> =
            std::collections::BTreeMap::new();
        for &(line, text) in &code {
            if let Some(name) = definition(text) {
                defined.entry(name).or_insert(line);
            }
        }

        let mut found = DefineBeforeUse {
            resolved: RefShape::ALL.iter().map(|&shape| (shape, 0)).collect(),
            ..Default::default()
        };
        for &(line, text) in &code {
            for (shape, name) in references(text) {
                let Some(&declared) = defined.get(name) else {
                    continue;
                };
                let tally = found
                    .resolved
                    .iter_mut()
                    .find(|(s, _)| *s == shape)
                    .expect("every shape is tallied");
                tally.1 += 1;
                if declared > line {
                    found.violations.push((line, name.to_string(), declared));
                }
            }
        }
        found
    }

    /// Every shipped example reads define-before-use: a reader walking the file top
    /// to bottom never meets a `run_agent`/`run_workflow`/`in_sandbox`/whole-service
    /// `sandbox`/`afkd_*` reference to a name the file has not shown yet. The DSL
    /// does not require this (only `const`/`map` force it — ADR-0051 §7 / ADR-0061
    /// §7); it is house style for the material we ship, so the teaching corpus reads
    /// the way the language already makes people write.
    ///
    /// It works on **source text**, not on a loaded [`Config`]: the lowered model
    /// keeps agents, workflows and services in three separate `Vec`s, so their
    /// interleaved source order is gone by then, and `RawConfig` — which does carry
    /// a merged-order rank — is `pub(crate)` to `afkd-config`. Source text is the
    /// honest oracle anyway: the contract is about what a *reader* meets first.
    ///
    /// `examples/gallery/conf.d/*.conf` is out of the walk's reach by construction
    /// (`discover_shipped_configs` reads `examples/` and `examples/gallery/` only),
    /// harmlessly: both fragments declare a service and reference nothing.
    #[test]
    fn every_shipped_example_defines_a_name_before_it_uses_it() {
        let mut violations = Vec::new();
        let mut seen: Vec<(RefShape, usize)> =
            RefShape::ALL.iter().map(|&shape| (shape, 0)).collect();

        for file in discover_shipped_configs() {
            let source = std::fs::read_to_string(format!("{EXAMPLES_ROOT}/{file}"))
                .unwrap_or_else(|e| panic!("{file} is readable: {e}"));
            let found = scan_define_before_use(&source);
            for (line, name, declared) in found.violations {
                violations.push(format!(
                    "  {file}:{line} uses `{name}`, defined below at :{declared}"
                ));
            }
            for ((_, total), (_, count)) in seen.iter_mut().zip(found.resolved) {
                *total += count;
            }
        }

        assert!(
            violations.is_empty(),
            "shipped examples must define a name above its first use; move the \
             definition up:\n{}",
            violations.join("\n")
        );

        // Non-vacuity: a matcher that silently stops matching reds here instead of
        // passing. Every shape below has at least one instance in today's corpus
        // (16 `run_agent`, 7 `run_workflow`, 3 `in_sandbox`, 1 service `sandbox`
        // property in `gallery/06-sandbox.conf`, 4 `afkd_*` verbs in
        // `gallery/23-service-control.conf`, 4 service `queue` properties — 3 in
        // `gallery/29-queue-priority.conf` and the lane-mate in `gallery/23`), so a
        // zero means the scan went blind —
        // not that the corpus grew quieter.
        for (shape, count) in seen {
            assert!(
                count > 0,
                "the define-before-use scan resolved no `{}` reference — the matcher \
                 has gone blind, or the last example using that shape was reworded",
                shape.label(),
            );
        }
    }

    /// A config written to break the define-before-use scanner: a comment that
    /// *names* two reference shapes, a multi-line `"""` prompt that does the same, a
    /// unicode path carrying a `#` inside its string, the two-space `sandbox  NAME`
    /// property `gallery/06-sandbox.conf` really writes, a `queue NAME { … }`
    /// reference whose same-line bag must not read as the name, an `afkd_stop self`
    /// (which names no declaration), a `run_agent` borrowed from an `include`, and
    /// exactly one genuine violation. Every one of the six shapes appears exactly
    /// once, so the fixture also pins the tally.
    ///
    /// The same text, byte-for-byte, is the fixture of
    /// `every_conf_snippet_defines_a_name_before_it_uses_it`'s sibling assertion in
    /// `crates/cli/tests/config_manuals.rs`. The two scanners are deliberate copies
    /// (no shared test util, and neither crate should depend on the other's test
    /// tree), so this fixture is what keeps them honest: both must report the same
    /// single violation at the same lines and the same one-of-each tally, and a copy
    /// that drifts reds on its own side.
    const DEFINE_BEFORE_USE_FIXTURE: &str = r#"# Adversarial fixture for the define-before-use scan.

agent scribe {
  worker claude { model opus }
}

sandbox repo-only {
  network    none
  read_write "/srv/données/#cache"   # a `#` inside the string, then a real comment
}

workflow ship_task {
  in_sandbox repo-only {
    run_agent scribe {
      prompt """
        Prose, never config: do not run_agent nightwatch or in_sandbox scratch-only here,
        even though both are declared further down. Wide, and unicode — 世界 ✓.
      """
    }
    # `planner` comes from an include, so the scan has nothing to order it against.
    run_agent planner { prompt """Plan the work; write no code yet.""" }
  }
}

service watchdog {
  work_dir "/srv/web"
  sandbox  repo-only   # sugar: wraps each body in in_sandbox repo-only, not in_sandbox scratch-only
  trigger interval { every 10m }
  run {
    run_workflow ship_task
    afkd_stop    self               # `self` is the running service, not a declaration
    afkd_restart api_server         # …but this one is declared BELOW: the violation
  }
}

service api_server {
  trigger interval { every 30s }
  run { run_cmd "curl -fsS http://localhost:8080/health" }
}

agent nightwatch {
  worker claude { model sonnet }
}

sandbox scratch-only {
  network    none
  read_write "/tmp/scratch"
}

queue 媒体-heavy

service ingest {
  work_dir "/srv/média"
  queue    媒体-heavy { priority high }   # a run of spaces, then the same-line bag
  trigger interval { every 5m }
  run { run_cmd "./ingest.sh" }
}
"#;

    #[test]
    fn the_define_before_use_scan_reports_the_one_violation_in_an_adversarial_config() {
        // The corpus guard above is a positive over material that is now clean, so on
        // its own it cannot show the scan still REPORTS anything. This drives the
        // negative — and every trap that would make a lazier matcher either miss the
        // real violation or invent a fake one.
        let found = scan_define_before_use(DEFINE_BEFORE_USE_FIXTURE);

        assert_eq!(
            found.violations,
            [(32, "api_server".to_string(), 36)],
            "exactly one violation, named with both line numbers: `afkd_restart \
             api_server` at :32 against `service api_server` at :36. Anything else \
             means the comment on :27 or the `\"\"\"` prompt on :15-18 leaked into the \
             scan, or the include-borrowed `run_agent planner` on :21 resolved."
        );

        // One of each shape, so no arm is silently dead — and `planner` (line 21,
        // include-borrowed) and `self` are both absent from the tally.
        assert_eq!(
            found.resolved,
            [
                (RefShape::RunAgent, 1),
                (RefShape::RunWorkflow, 1),
                (RefShape::InSandbox, 1),
                (RefShape::SandboxProperty, 1),
                (RefShape::ServiceControl, 1),
                (RefShape::QueueProperty, 1),
            ]
        );

        // The fixture is a real config, not a lookalike: the thing the scan reads is
        // the thing afkd would load.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fixture.conf");
        std::fs::write(
            &path,
            DEFINE_BEFORE_USE_FIXTURE.replace("run_agent planner", "run_agent scribe"),
        )
        .expect("write the fixture");
        validate(&path, &ProviderRegistry::builtin())
            .expect("the fixture is a config afkd validates");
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

    /// The three shipped examples that write `read_write` on **two lines** — a
    /// literal tree, then the per-run scratch dir — behave as their inline comments
    /// say: both lines reach the policy, in source order. The first atom is the
    /// **const-resolved** value (the const pass rewrites `@{REPO}`/`@{ROOT}` at
    /// load) while `@{run:scratch_dir}` stays a literal ref for the composer to
    /// late-bind (ADR-0011 §4.3). Table-driven, so a fourth example with the shape
    /// is one line.
    #[test]
    fn every_two_line_sandbox_example_grants_both_lines() {
        for (file, first) in [
            ("afkd.conf", "/home/user/Projects/acme"),
            ("gallery/06-sandbox.conf", "/path/to/repo"),
            ("gallery/24-constants.conf", "/home/user/Projects/acme"),
        ] {
            let path = format!("{EXAMPLES_ROOT}/{file}");
            let config = load(&path).unwrap_or_else(|e| panic!("{file} parses: {e:?}"));
            let sandbox = config
                .sandboxes
                .iter()
                .find(|sb| sb.name == "repo-only")
                .unwrap_or_else(|| panic!("{file} defines `sandbox repo-only`"));
            assert_eq!(
                sandbox.policy.list("read_write"),
                vec![first.to_string(), "@{run:scratch_dir}".to_string()],
                "{file}: both read_write lines reach the policy, in source order",
            );
        }
    }

    #[test]
    fn default_config_template_parses_and_validates() {
        // The embedded `assets/default-config.conf` is the commented template
        // afkd seeds into ~/.config/afkd/afkd.conf on first run (ADR-0020 §5). Its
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
            &ProviderRegistry::builtin(),
            &config,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("the embedded config template constructs");
        validate(path, &ProviderRegistry::builtin())
            .expect("the embedded config template validates through the public wrapper");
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
            &ProviderRegistry::builtin(),
            &config,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
        let err = validate(&path, &ProviderRegistry::builtin())
            .expect_err("an unknown trigger kind must fail validation");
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
        let err = validate(&path, &ProviderRegistry::builtin())
            .expect_err("a service with no trigger must fail validation");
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
        validate(&good, &ProviderRegistry::builtin()).expect("a jittered `every` range validates");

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
        let err = validate(&bad, &ProviderRegistry::builtin())
            .expect_err("an equal-bounds range must fail validation");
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
        let report = validate_report(&path, &ProviderRegistry::builtin());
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
        let report = validate_report(&path, &ProviderRegistry::builtin());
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
        assert_eq!(finding.fix_note(), "Remove the line");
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
        let report = validate_report(&path, &ProviderRegistry::builtin());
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
        let report = validate_report(&path, &ProviderRegistry::builtin());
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
        let report = validate_report(&path, &ProviderRegistry::builtin());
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
        let report = validate_report(&path, &ProviderRegistry::builtin());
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
              trigger monthly { day 1 15 last; at "09:00"; timezone "Asia/Kolkata" }
              run { run_cmd "true" }
            }
            "#,
        )
        .expect("write config");
        let report = validate_report(&path, &ProviderRegistry::builtin());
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
        let report = validate_report(&path, &ProviderRegistry::builtin());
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
        let err = validate(&path, &ProviderRegistry::builtin())
            .expect_err("a bad sandbox key must fail validation");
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

    /// ADR-0050 §2/§6b (ADR-0075 corrected): with **no** `runs_dir` directive,
    /// [`runs_base`] anchors on afkd's **state** directory's `runs`, so a service
    /// resolves to `<state dir>/runs/<service>` — the central default, not the service
    /// `work_dir`, and with no dot-directory. Pure over an explicit state dir, so no env
    /// is touched.
    #[test]
    fn runs_base_defaults_to_the_state_dir_runs() {
        let config = load_src("service alpha {\n  work_dir \"/srv/shared\"\n  trigger none\n  run { run_cmd \"true\" }\n}\n");
        let state = std::path::Path::new("/home/u/.local/state/afkd");
        let base = runs_base(&config, Some(state), &config.services[0].root);
        assert_eq!(
            base.join(&config.services[0].name),
            std::path::Path::new("/home/u/.local/state/afkd/runs/alpha")
        );
    }

    /// With no `runs_dir` **and** no anchor at all (an
    /// explicit `[PATH]` config with `$AFKD_HOME`/`$XDG_STATE_HOME`/`$HOME` unset),
    /// [`runs_base`] falls back to the project-relative `service_root/.afkd/runs` — the
    /// per-project namespace, which keeps its dot-directory and does NOT move with
    /// afkd's own files. The split constants (`PROJECT_RUNS_SUBDIR` vs `RUNS_LEAF`) are
    /// what stop these two drifting back together.
    #[test]
    fn runs_base_falls_back_to_the_project_namespace_without_an_anchor() {
        let config = load_src("service alpha {\n  work_dir \"/srv/shared\"\n  trigger none\n  run { run_cmd \"true\" }\n}\n");
        let base = runs_base(&config, None, &config.services[0].root);
        assert_eq!(base, std::path::Path::new("/srv/shared/.afkd/runs"));
    }

    /// ADR-0050 §2/§6b: a `runs_dir "<path>"` directive relocates **every**
    /// service's run tree wholesale under `<path>` (the value used verbatim, no
    /// `runs` leaf), and two services sharing a `work_dir` get **distinct**
    /// `<path>/<service>/` parents — the structural cross-service isolation that keeps
    /// them from colliding on an identical run name. The explicit base beats the state
    /// anchor, so the passed state dir is irrelevant.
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
    fn the_service_roster_collapses_a_pool_to_its_base_and_keeps_config_order() {
        // A pool's copies are the one service they are (ADR-0047 decision #8), so
        // `bosse+1`/`bosse+2` collapse onto `bosse` and the list carries one entry per
        // *authored* service, in config order — never a suffixed spelling a marker
        // could fail to match.
        let config = load_src(
            "service afkd::develop {\n  trigger trello { board_url \"https://trello.com/b/AbCdEf12/x\" }\n  run { run_cmd \"true\" }\n  instances 3\n}\n\
             service afkd::discuss {\n  trigger interval { every 1s }\n  run { run_cmd \"true\" }\n}\n",
        );
        assert!(
            config.services.iter().any(|s| s.name == "afkd::develop+1"),
            "the pool really did mint copies: {:?}",
            config.services.iter().map(|s| &s.name).collect::<Vec<_>>()
        );
        assert_eq!(
            service_roster(&config),
            ["afkd::develop", "afkd::discuss"],
            "one entry per authored service, base-spelled, in config order"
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
    fn the_service_sandbox_property_leaves_an_empty_lifecycle_body_empty() {
        // The property must not turn an EMPTY `init`/`cleanup` into one `in_sandbox`
        // step around nothing: that scope confines nothing, yet it makes the body
        // non-empty at the `ServiceRunner::run_body` seam, so the arm and the stop each
        // mint a run dir recording no step (45 of one field service's 46 dirs). Proven
        // on the built `SupervisedService`, beside a sibling carrying the same property
        // over a REAL `init` — the wrapped half is what stops the new arm over-applying.
        // `SupervisedService` exposes no trigger body, so the `run { }` leg is asserted
        // at the helper instead, in `wrap_service_sandbox_leaves_an_empty_body_unwrapped`.
        let cfg = load_src(
            r#"
            sandbox locked { network none }
            service boxed_idle {
              trigger interval { every 5s }
              sandbox locked
              init { }
              run { }
              cleanup { }
            }
            service boxed_busy {
              trigger interval { every 5s }
              sandbox locked
              init { run_cmd "i" }
              run { run_cmd "r" }
              cleanup { run_cmd "c" }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let services = build_services(
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("constructs");

        let idle = services.iter().find(|s| s.name == "boxed_idle").unwrap();
        assert!(
            idle.init.is_empty(),
            "an empty init stays empty under `sandbox NAME`, not [InSandbox {{ body: [] }}]: {:?}",
            idle.init
        );
        assert!(
            idle.cleanup.is_empty(),
            "and so does an empty cleanup: {:?}",
            idle.cleanup
        );

        // The same property over non-empty bodies is byte-for-byte today's wrapping.
        let busy = services.iter().find(|s| s.name == "boxed_busy").unwrap();
        assert!(matches!(
            busy.init.as_slice(),
            [Step::InSandbox { name, body }] if name == "locked" && body.len() == 1
        ));
        assert!(matches!(
            busy.cleanup.as_slice(),
            [Step::InSandbox { name, body }] if name == "locked" && body.len() == 1
        ));
    }

    #[test]
    fn wrap_service_sandbox_leaves_an_empty_body_unwrapped() {
        // The helper seam, called directly because it is the ONE path all three call
        // sites take — `init`, `cleanup`, and the trigger body, the last of which the
        // built `SupervisedService` does not expose (it moves into `ServiceDef`). An
        // empty `run { }` under the property therefore produces no `InSandbox` step for
        // the interpreter to enter, so no `[sbox] enter`/`leave` pair is narrated into a
        // `run.log` and no `sandbox` node is opened into a `trace.jsonl`.
        let body = vec![Step::RunCmd {
            cmd: "r".into(),
            timeout: None,
            detached: false,
        }];
        let locked = Some("locked".to_string());

        assert!(
            wrap_service_sandbox(&locked, &[]).is_empty(),
            "an empty body under `sandbox NAME` stays empty"
        );
        // Parity: the same property over a real step still wraps exactly as before, so
        // the empty arm cannot over-apply.
        assert!(
            matches!(
                wrap_service_sandbox(&locked, &body).as_slice(),
                [Step::InSandbox { name, body: inner }] if name == "locked" && inner == &body
            ),
            "a non-empty body is still wrapped outermost"
        );
        // Parity: the unsandboxed arm is untouched on both shapes.
        assert!(wrap_service_sandbox(&None, &[]).is_empty());
        assert_eq!(wrap_service_sandbox(&None, &body), body);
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &issue,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &pr,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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

    // --- ADR-0047 `auto`: the two non-fatal pool warnings ----------------------

    /// A minimal, buildable trigger body per **registered** kind. Settings only — the
    /// claim-bearing bit is never spelled here; it is read off the built trigger. A newly
    /// registered kind that nobody adds a row for fails
    /// [`auto_warns_exactly_when_the_trigger_claims_no_work`] rather than slipping
    /// through unconsidered.
    const TRIGGER_BODIES: &[(&str, &str)] = &[
        ("interval", r#"{ every "1m" }"#),
        ("daily", r#"{ at "02:00" }"#),
        ("hourly", r#"{ at ":15" }"#),
        ("monthly", r#"{ day "first-mon"; at "09:15" }"#),
        ("fswatch", r#"{ paths "/repo" }"#),
        ("webhook", r#"{ id "a-long-enough-webhook-id-000000000" }"#),
        ("none", "{ }"),
        (
            "trello",
            r#"{ board "https://trello.com/b/abc/board"; api_key "k"; token "t";
                 pick_from "Up for Grabs" }"#,
        ),
        (
            "gitea",
            r#"{ base_url "https://gitea.example.com"; repo "acme/widgets"; token "t";
                 source_label "afkd/ready" }"#,
        ),
        (
            "gitea_pr_review",
            r#"{ base_url "https://gitea.example.com"; repo "acme/widgets"; token "t";
                 author_me }"#,
        ),
        (
            "gitlab",
            r#"{ base_url "https://gitlab.example.com"; project "group/widgets"; token "t";
                 source_label "afkd::ready" }"#,
        ),
        (
            "gitlab_mr_review",
            r#"{ base_url "https://gitlab.example.com"; project "group/widgets"; token "t";
                 author_me }"#,
        ),
        (
            "github",
            r#"{ host "github.com"; repo "acme/widgets"; token "t";
                 source_label "afkd/ready" }"#,
        ),
        (
            "github_pr_review",
            r#"{ host "github.com"; repo "acme/widgets"; token "t"; author_me }"#,
        ),
    ];

    /// The `instances auto` warnings a wiring pass over `src` raises, by variant name.
    fn pool_warnings(src: &str) -> Vec<ConfigWarning> {
        let config = load_src(src);
        let (_findings, warnings) = collect_wiring_errors(
            &ProviderRegistry::builtin(),
            &config,
            Path::new("/etc/afkd.conf"),
        );
        warnings
            .into_iter()
            .filter(|w| {
                matches!(
                    w,
                    ConfigWarning::AutoInstancesWithoutClaims { .. }
                        | ConfigWarning::AutoInstancesOnQueue { .. }
                )
            })
            .collect()
    }

    /// **The parity that keeps the seven-vs-seven split honest.** `instances auto` only
    /// buys throughput behind a trigger that *claims* work, and the built trigger already
    /// declares that (`provides_thread`, set at each factory site). So the warning is
    /// asserted against **that bool**, read off the same build the warning reads — not
    /// against a second kind→bool list this test would have to keep in step.
    ///
    /// Table-driven over every **registered** kind, so a new vendor kind joins
    /// automatically: it fails here for want of a settings row, and then its row proves
    /// its own claim bit.
    #[test]
    fn auto_warns_exactly_when_the_trigger_claims_no_work() {
        let registry = ProviderRegistry::builtin();
        let kinds = registry.trigger_kinds();
        let mut covered: Vec<&str> = TRIGGER_BODIES.iter().map(|(kind, _)| *kind).collect();
        covered.sort_unstable();
        assert_eq!(
            covered, kinds,
            "every registered trigger kind needs a settings row in TRIGGER_BODIES",
        );

        let groups = ChildProcessGroups::new();
        let mut claiming = 0usize;
        for (kind, body) in TRIGGER_BODIES {
            let src = format!(
                "service bosse {{\n  instances auto\n  work_dir \"/repo\"\n  \
                 trigger {kind} {body}\n  run {{ run_cmd \"true\" }}\n}}\n"
            );
            let config = load_src(&src);
            let built = build_service_trigger(&registry, &config, &config.services[0], &groups)
                .unwrap_or_else(|e| panic!("`{kind}` must build: {e}"));
            let warned = pool_warnings(&src)
                .into_iter()
                .filter(|w| matches!(w, ConfigWarning::AutoInstancesWithoutClaims { .. }))
                .count();
            assert_eq!(
                warned == 1,
                !built.provides_thread,
                "`{kind}`: the pool warning must be raised exactly when the trigger claims \
                 no work (provides_thread = {})",
                built.provides_thread,
            );
            claiming += usize::from(built.provides_thread);
        }
        assert_eq!(claiming, 7, "seven registered kinds claim work");
    }

    #[test]
    fn the_pool_warning_names_the_service_and_its_trigger_kind() {
        // The operator has to know *which* service and *why*, and the fault sites at the
        // authored block header — `Service` carries no `instances` line, and the header is
        // what they edit. Stamped with the root config path like every other wiring warning.
        let warnings = pool_warnings(
            "service bosse {\n  instances auto\n  trigger interval { every \"1m\" }\n  \
             run { run_cmd \"true\" }\n}\n",
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        match &warnings[0] {
            ConfigWarning::AutoInstancesWithoutClaims {
                service,
                kind,
                line,
                file,
            } => {
                assert_eq!(service, "bosse");
                assert_eq!(kind, "interval");
                assert_eq!(*line, 1, "the authored block header");
                assert_eq!(file, Path::new("/etc/afkd.conf"));
            }
            other => panic!("expected AutoInstancesWithoutClaims, got {other:?}"),
        }
        assert!(warnings[0].card_body().contains("bosse"));
        assert!(warnings[0].location().starts_with("/etc/afkd.conf:"));
    }

    #[test]
    fn an_auto_pool_on_a_queue_warns_and_still_builds() {
        // The lane serializes every fire on it, so the pool buys no capacity.
        // Bad, but well-defined — a warning, and the config still loads, builds and runs.
        // The queue name crosses **resolved** (the namespace walk's canonical spelling),
        // which is what the operator sees in the info view's `Queue` row.
        let src = "queue ops::lane\nservice ops::bosse {\n  instances auto\n  \
                   queue lane\n  trigger trello {\n    board \"https://trello.com/b/abc/board\"\n\
                   api_key \"k\"\n    token \"t\"\n    pick_from \"Up for Grabs\"\n  }\n  \
                   run { run_cmd \"true\" }\n}\n";
        let warnings = pool_warnings(src);
        assert_eq!(
            warnings.len(),
            1,
            "a claim-bearing pool on a lane: {warnings:?}"
        );
        match &warnings[0] {
            ConfigWarning::AutoInstancesOnQueue { service, queue, .. } => {
                assert_eq!(service, "ops::bosse");
                assert_eq!(queue, "ops::lane", "the resolved lane name");
            }
            other => panic!("expected AutoInstancesOnQueue, got {other:?}"),
        }
        // Non-fatal: it builds, and the pool runs.
        let config = load_src(src);
        build_services(
            &ProviderRegistry::builtin(),
            &config,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("a warned pool still builds");
    }

    #[test]
    fn an_auto_pool_warns_on_a_narrow_lane_but_not_a_wide_one() {
        // The warning's whole claim is "the lane serializes the copies", and at
        // `parallelism 2` that is false — two copies firing at once is what the operator
        // bought. A **paused** lane is the sharper version of the same wedge: no copy
        // fires at all, so it earns the word too. One config, three claim-bearing pools,
        // one on each kind of lane: two warnings, naming the narrow lane and the paused
        // one, and none for the wide one.
        let pool = |name: &str, lane: &str| {
            format!(
                "service {name} {{\n  instances auto\n  queue {lane}\n  \
                 trigger trello {{\n    board \"https://trello.com/b/abc/board\"\n    \
                 api_key \"k\"\n    token \"t\"\n    pick_from \"Up for Grabs\"\n  }}\n  \
                 run {{ run_cmd \"true\" }}\n}}\n"
            )
        };
        let src = format!(
            "queue narrow\nqueue wide {{ parallelism 2 }}\nqueue paused {{ parallelism 0 }}\n{}{}{}",
            pool("媒体::patient", "narrow"),
            pool("媒体::eager", "wide"),
            pool("媒体::held", "paused"),
        );
        let named: Vec<(String, String)> = pool_warnings(&src)
            .into_iter()
            .filter_map(|w| match w {
                ConfigWarning::AutoInstancesOnQueue { service, queue, .. } => {
                    Some((service, queue))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            named,
            vec![
                ("媒体::patient".to_string(), "narrow".to_string()),
                ("媒体::held".to_string(), "paused".to_string()),
            ],
            "a lane of one and a paused lane, never the wide one"
        );
    }

    #[test]
    fn a_fixed_count_and_a_plain_service_never_warn() {
        // Both warnings key on `pool`, not on `instances`: a fixed count expands at load
        // and leaves nothing behind, so neither an `instances 3` nor a plain service on a
        // timer or a lane earns a word.
        for src in [
            "service bosse { trigger interval { every \"1m\" } run { run_cmd \"true\" } }",
            "service bosse { instances 3; trigger interval { every \"1m\" } run { run_cmd \"true\" } }",
            "queue lane\nservice bosse { instances 3; queue lane; trigger interval { every \"1m\" } \
             run { run_cmd \"true\" } }",
        ] {
            assert!(pool_warnings(src).is_empty(), "for {src:?}");
        }
    }

    #[test]
    fn both_gitea_kinds_are_registered_trigger_kinds() {
        // Both kinds appear in the registry's candidate set (so the "did you mean…?"
        // hint and kind resolution see them).
        let providers = ProviderRegistry::builtin();
        let kinds = providers.trigger_kinds();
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
        let providers = ProviderRegistry::builtin();
        let kinds = providers.trigger_kinds();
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &issue,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &mr,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &issue,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &pr,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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

        let providers = ProviderRegistry::builtin();
        let kinds = providers.trigger_kinds();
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
        for key in afkd_codex::settings_keys() {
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
    fn skill_prep_declares_both_providers_staging_subdirs_and_the_project_root() {
        // ADR-0017 §4/§8 Revision §2: the assembled skill-prep config (a) maps EACH
        // registered worker kind to its declared scratch-relative staging subdir (read
        // from the provider, not spelled here) and leaves an unknown kind unmapped
        // (no skills concept — which is why a registered kind missing here would make
        // its agents' `skills` a silent no-op), and (b) resolves the project search
        // root under `<service root>/.afkd/skills`.
        let cfg = load_src(r#"service s { work_dir "/repo"; trigger interval { } }"#);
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
        // The project root (search root 1) is the service root joined with the
        // committed-skills subdir — a real, resolvable name would link from there.
        let prep_root = skill_prep_for(&cfg.services[0], &ProviderRegistry::builtin());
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
        // ADR-0017 §5, ADR-0075: the user tier `~/.config/afkd/skills` (root 2)
        // resolves a skill planted there. Drive the REAL `skill_prep_for` against a temp
        // `$HOME` with a `trello` tree under it, so this proves resolution finds an
        // override there (a physical root, shadowing the bundled embed).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        let user_skill = user_skills_in(tmp.path()).join("trello");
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
        let prep = skill_prep_for(&cfg.services[0], &ProviderRegistry::builtin());
        let fs = afkd_system::RealFileSystem::new();
        let resolved = prep.resolve(&["trello".into()], &fs);
        restore_home(prior);

        assert_eq!(resolved.len(), 1, "the bundled skill resolves via root 2");
        assert_eq!(resolved[0].name, "trello");
        assert_eq!(resolved[0].dir(), Some(user_skill.as_path()));
    }

    #[test]
    fn skill_prep_root_2_derives_from_afkd_home_when_set() {
        // ADR-0075: root 2 (`<config dir>/skills`) follows the config anchor, so when
        // `$AFKD_HOME` is set — naming afkd's directory ITSELF, flat — it is
        // `$AFKD_HOME/skills`, with no `.afkd` and no `afkd` leaf. Plant the skill
        // under an `$AFKD_HOME` temp dir, point `$HOME` at a DIFFERENT (unseeded) dir,
        // and prove resolution finds it via the override tier.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let afkd_home = tempfile::tempdir().expect("tempdir");
        let other_home = tempfile::tempdir().expect("tempdir");
        let user_skill = afkd_home.path().join(SKILLS_SUBDIR_LEAF).join("trello");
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
        let prep = skill_prep_for(&cfg.services[0], &ProviderRegistry::builtin());
        let fs = afkd_system::RealFileSystem::new();
        let resolved = prep.resolve(&["trello".into()], &fs);
        restore_home(prior);

        assert_eq!(resolved.len(), 1, "root 2 derives from $AFKD_HOME");
        assert_eq!(resolved[0].dir(), Some(user_skill.as_path()));
    }

    #[test]
    fn skill_prep_precedence_project_root_shadows_user_root() {
        // ADR-0020 §6: precedence is preserved with root 3 gone — a project-local
        // skill (root 1, `<service root>/.afkd/skills` — ADR-0019's namespace, which
        // does NOT move) of the same name shadows the user's (root 2,
        // `~/.config/afkd/skills`). Plant the SAME skill name under both
        // roots and assert `skill_prep_for` resolves it from the PROJECT dir.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let project = tmp.path().join("project");

        // Same skill name under each root, distinguishable by its dir path.
        let user_skill = user_skills_in(&home).join("dup").join("skill");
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
        let prep = skill_prep_for(&cfg.services[0], &ProviderRegistry::builtin());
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
        bootstrap_into(&config_dir_in(tmp.path())).expect("bootstrap the temp config dir");
        assert!(
            !user_skills_in(tmp.path()).exists(),
            "the user tier is absent even after a bootstrap"
        );

        let prior = swap_home(Some(tmp.path().to_str().expect("utf8 temp path")));
        let cfg =
            load_src(r#"service s { work_dir "/no-project-skills-here"; trigger interval { } }"#);
        let prep = skill_prep_for(&cfg.services[0], &ProviderRegistry::builtin());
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
        // ADR-0062 amendment: an override in root 2 (`~/.config/afkd/skills`) always wins over
        // the bundled embed. Plant a `trello` skill under the user tier — hand-created,
        // which since ADR-0062 §13 is the only way that tier comes to exist — and
        // assert `skill_prep_for` resolves it from the OVERRIDE (a physical `Root`),
        // not the embed.
        use afkd_engine::skills::SkillSource;
        let _guard = ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        let override_skill = user_skills_in(tmp.path()).join("trello");
        std::fs::create_dir_all(&override_skill).expect("seed override skill dir");
        std::fs::write(
            override_skill.join("SKILL.md"),
            "---\ndescription: d\n---\n",
        )
        .expect("write");

        let prior = swap_home(Some(tmp.path().to_str().expect("utf8 temp path")));
        let cfg =
            load_src(r#"service s { work_dir "/no-project-skills-here"; trigger interval { } }"#);
        let prep = skill_prep_for(&cfg.services[0], &ProviderRegistry::builtin());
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
              trigger daily { at "09:00" "17:00"; days mon tue wed thu fri; timezone "America/Chicago" }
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("a valid override variant validates");
    }

    #[test]
    fn resolved_agents_skips_a_retuning_call_to_an_unknown_agent() {
        // A retuning `run_agent` override that names an agent no `agent` block defines has
        // no base to build a variant from, so `resolved_agents` registers nothing for it
        // and does not panic — the interpreter's `unknown agent` fault is the backstop
        // (ADR-0007 §5.1). Unreachable from a *loaded* config since `validate` resolves
        // every `run_agent` name, so the unknown name is written onto the step after the
        // load: this pins the guard itself, not a config that can exist.
        let mut cfg = load_src(
            r#"
            agent coder { worker claude { effort low } }
            service tick {
              trigger interval { }
              run { run_agent coder { worker { model opus } } }
            }
            "#,
        );
        match &mut cfg.services[0].on_trigger[0] {
            Step::RunAgent { name, .. } => *name = "ghost".to_string(),
            other => panic!("expected a run_agent step, got {other:?}"),
        }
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
        gather_with(&ProviderRegistry::builtin(), src)
    }

    /// [`gather_for`] against an explicit registry — the seam a plugin-provided kind's
    /// declared requirements arrive through (ADR-0082). `gather_for` delegates here, so the
    /// two can never describe different halves of `doctor`.
    fn gather_with(providers: &ProviderRegistry, src: &str) -> Vec<HostRequirement> {
        let cfg = load_src(src);
        let process_groups = ChildProcessGroups::new();
        let services = build_services(
            providers,
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
    fn gather_collects_a_codex_executable_requirement() {
        // The second worker kind reaches the same seam: a config wiring a codex agent
        // declares an executable requirement for `codex`, so `afkd doctor` reports the
        // CLI as a host need (and fails when it is absent, which on this host it is).
        // Captured at the construct boundary as node data, with no construct named here
        // (ADR-0014 §7).
        let reqs = gather_for(
            r#"
            agent codexer { worker codex { model "gpt-5.1-codex"; effort high } }
            service tick {
              trigger interval { }
              run { run_agent codexer { prompt "hi" } }
            }
            "#,
        );
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                HostRequirement::Executable { program, .. } if program == "codex"
            )),
            "expected a codex executable requirement, got {reqs:?}"
        );
        // ...and nothing claude-flavoured leaked in: the router built exactly the one
        // provider this config named.
        assert!(
            !reqs.iter().any(|r| matches!(
                r,
                HostRequirement::Executable { program, .. } if program == "claude"
            )),
            "a codex-only config needs no claude: {reqs:?}"
        );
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
    fn gather_still_probes_the_policy_of_a_sandboxed_service_with_empty_bodies() {
        // The service-level `sandbox NAME` property no longer wraps an EMPTY body, so
        // a service whose `init`/`run`/`cleanup` are all empty carries no `InSandbox`
        // step at all. `doctor` must still probe its policy: `confinable_stacks` folds
        // `service.sandbox` in from the CONFIG, not from the built body, so the
        // requirement survives — and it is that requirement `doctor` walks.
        let reqs = gather_for(
            r#"
            sandbox locked { network none; read_write "/repo" }
            service boxed_idle {
              work_dir "/repo"
              trigger interval { }
              sandbox locked
              init { }
              run { }
              cleanup { }
            }
            "#,
        );
        let confinables: Vec<_> = reqs
            .iter()
            .filter(|r| matches!(r, HostRequirement::Confinable { .. }))
            .collect();
        assert_eq!(
            confinables.len(),
            1,
            "the property still declares one probe: {reqs:?}"
        );
        assert!(
            matches!(confinables[0], HostRequirement::Confinable { name, .. } if name == "locked"),
            "and it still names the policy: {confinables:?}"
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
        let report = validate_report(&path, &ProviderRegistry::builtin());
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
    fn doctor_front_half_fails_an_unresolvable_codex_skill() {
        // The `HostRequirement::Skill` path is kind-blind, and this pins that a codex
        // agent is genuinely wired into it rather than silently skill-less: the same
        // unresolvable name on a `worker codex` agent fails the gate exactly as it does
        // on a claude one, naming the tiers it looked in.
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = unbundled_skill_src(tmp.path()).replace("worker claude", "worker codex");
        let reqs = gather_for(&src);
        let findings = skill_findings(&reqs);
        assert_eq!(findings.len(), 1, "one declared skill ⇒ one row: {reqs:?}");
        let (target, outcome, reason) = &findings[0];
        assert_eq!(target, "trello/commenting");
        assert_eq!(*outcome, ProbeOutcome::NotReady);
        assert!(reason.contains("the bundled skills"), "{reason}");
        assert!(
            !probe_host(&reqs, None, &ChildProcessGroups::new()).is_ready(),
            "an unresolvable skill fails the gate for a codex agent too"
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
        let report = validate_report(&path, &ProviderRegistry::builtin());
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
        let report = validate_report(&path, &ProviderRegistry::builtin());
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
        // from the embed but present in the user tier `$AFKD_HOME/skills` (the flat
        // override, ADR-0075) WARNS in `validate` (which
        // may not stat, so it cannot know better) and PASSES `doctor` (which may, and
        // does). A change that hard-errors in `validate` cannot pass this test. The
        // user-root half also pins hermeticity's second tier: the planted root is
        // reachable and still does not silence the warning.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let home = tempfile::tempdir().expect("tempdir");
        let planted = home.path().join("skills/team/helper");
        std::fs::create_dir_all(&planted).expect("skill dir");
        std::fs::write(planted.join("SKILL.md"), "---\nname: helper\n---\n")
            .expect("write SKILL.md");
        let work = tempfile::tempdir().expect("tempdir");
        let src = unbundled_skill_src(work.path()).replace("trello/commenting", "team/helper");
        let path = work.path().join("selfdev.conf");
        std::fs::write(&path, &src).expect("write config");

        let prior = swap_afkd_home(Some(&home.path().display().to_string()), None);
        let report = validate_report(&path, &ProviderRegistry::builtin());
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

    /// Plant `<root>/<plugin>/skills/<skill>/SKILL.md` with the given frontmatter body —
    /// the layout a plugin supplies a skill through (ADR-0082 amendment). Planted before
    /// [`registry_with`] discovers the plugin, since discovery reads the tree.
    fn plant_plugin_skill(root: &Path, plugin: &str, skill: &str, frontmatter: &str) -> PathBuf {
        let dir = root.join(plugin).join("skills").join(skill);
        std::fs::create_dir_all(&dir).expect("skill dir");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {skill}\n{frontmatter}---\n\n# {skill}\n\nDo the thing.\n"),
        )
        .expect("write SKILL.md");
        dir
    }

    #[test]
    fn a_plugin_supplied_skill_is_silent_in_validate_and_resolves_for_doctor() {
        // The plugin tier end to end at the app seam (ADR-0082 amendment), over BOTH
        // spellings the mechanism has to carry: the flat `inbox/triage` and the scoped
        // `@testplugs/webui/triage`. `validate` raises no unbundled-skill note for either
        // — with plugins in play the note would otherwise fire on every CORRECT name —
        // and `doctor`'s front half resolves both to the plugin's own directory.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let plugins_root = tempfile::tempdir().expect("tempdir");
        let flat = plant_plugin_skill(plugins_root.path(), "inbox", "triage", "");
        let scoped = plant_plugin_skill(plugins_root.path(), "@testplugs/webui", "triage", "");
        // Both plugins land in ONE registry, so a flat and a scoped name are carried at
        // once — which is what makes "at most one plugin can match a name" observable
        // rather than assumed. A conf-pack beside a companion also pins that a skill is
        // data: neither shape declares a kind.
        plant_manifest(
            plugins_root.path(),
            "inbox",
            "name = \"inbox\"\nversion = \"0.3.1\"\nproto = 1\nshape = \"conf-pack\"\n\
             source = \"https://github.com/example/afkd-inbox\"\n",
        );
        plant_manifest(
            plugins_root.path(),
            "@testplugs/webui",
            "name = \"@testplugs/webui\"\nversion = \"1.0.0\"\nproto = 1\n\
             shape = \"companion\"\nsource = \"/home/u/src/afkd-webui\"\nexec = \"webui\"\n",
        );
        let providers = registry_over(plugins_root.path());

        let work = tempfile::tempdir().expect("tempdir");
        let src = format!(
            "agent bot {{ worker claude {{ skills inbox/triage @testplugs/webui/triage }} }}\n\
             service discuss {{\n\
             \x20 work_dir \"{}\"\n\
             \x20 trigger interval {{ }}\n\
             \x20 run {{ run_agent bot {{ prompt \"x\" }} }}\n\
             }}\n",
            work.path().display()
        );
        let path = work.path().join("selfdev.conf");
        std::fs::write(&path, &src).expect("write config");

        // An isolated home, so neither physical root can be the thing that answers.
        let home = tempfile::tempdir().expect("tempdir");
        let prior = swap_afkd_home(Some(&home.path().display().to_string()), None);
        let report = validate_report(&path, &providers);
        let findings = skill_findings(&gather_with(&providers, &src));
        restore_home(prior);

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(
            unbundled_warnings(&report),
            vec![],
            "a name an installed plugin supplies is not unbundled",
        );
        assert_eq!(
            findings,
            vec![
                (
                    "inbox/triage".to_string(),
                    ProbeOutcome::Ready,
                    format!("found at {}", flat.join("SKILL.md").display()),
                ),
                (
                    "@testplugs/webui/triage".to_string(),
                    ProbeOutcome::Ready,
                    format!("found at {}", scoped.join("SKILL.md").display()),
                ),
            ],
            "doctor stats the plugin tier and passes both spellings",
        );
    }

    #[test]
    fn a_name_no_installed_plugin_supplies_still_warns_and_names_the_plugin_dir() {
        // The pair that is the point: the inventory is EXACT, so a typo in either half
        // is caught. A leaf the installed plugin does not carry warns, and so does a
        // name whose plugin is not installed at all — and `doctor`'s "looked in" list
        // names the plugin's own `skills` directory, because the report reads the same
        // `candidate_dirs` resolution walks.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let plugins_root = tempfile::tempdir().expect("tempdir");
        plant_plugin_skill(plugins_root.path(), "inbox", "triage", "");
        let providers = registry_with(
            plugins_root.path(),
            "inbox",
            "name = \"inbox\"\nversion = \"0.3.1\"\nproto = 1\nshape = \"conf-pack\"\n\
             source = \"https://github.com/example/afkd-inbox\"\n",
        );

        let work = tempfile::tempdir().expect("tempdir");
        // `inbox/triag` — the leaf misspelled — and `outbox/triage`, whose plugin is not
        // installed.
        let src = unbundled_skill_src(work.path()).replace(
            "skills trello/commenting",
            "skills inbox/triag outbox/triage",
        );
        let path = work.path().join("selfdev.conf");
        std::fs::write(&path, &src).expect("write config");

        let home = tempfile::tempdir().expect("tempdir");
        let prior = swap_afkd_home(Some(&home.path().display().to_string()), None);
        let report = validate_report(&path, &providers);
        let findings = skill_findings(&gather_with(&providers, &src));
        restore_home(prior);

        let warned: Vec<&str> = unbundled_warnings(&report).iter().map(|w| w.1).collect();
        assert_eq!(warned, vec!["inbox/triag", "outbox/triage"]);
        assert!(
            findings.iter().all(|f| f.1 == ProbeOutcome::NotReady),
            "doctor still fails both: {findings:?}"
        );
        // The installed plugin's own skills directory is among the places looked, so the
        // reason tells an operator where the skill was expected to be.
        let expected = plugins_root
            .path()
            .join("inbox/skills/triag/SKILL.md")
            .display()
            .to_string();
        assert!(
            findings[0].2.contains(&expected),
            "the plugin path is named among the candidates: {findings:?}"
        );
        // The uninstalled plugin contributes no candidate at all — no extra statting for
        // a prefix that matches nothing installed.
        assert!(
            !findings[1].2.contains("outbox/skills"),
            "an uninstalled plugin offers no candidate: {findings:?}"
        );
    }

    #[test]
    fn a_plugin_skills_requires_executables_is_probed() {
        // ADR-0044 reaches a plugin skill for free: it resolves to a `Root` like any
        // other on-disk skill, so its frontmatter is read and each program it declares
        // becomes an `Executable` requirement.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let plugins_root = tempfile::tempdir().expect("tempdir");
        plant_plugin_skill(
            plugins_root.path(),
            "inbox",
            "triage",
            "requires-executables: [afkd-no-such-tool]\n",
        );
        let providers = registry_with(
            plugins_root.path(),
            "inbox",
            "name = \"inbox\"\nversion = \"0.3.1\"\nproto = 1\nshape = \"conf-pack\"\n\
             source = \"https://github.com/example/afkd-inbox\"\n",
        );
        let work = tempfile::tempdir().expect("tempdir");
        let src = unbundled_skill_src(work.path())
            .replace("skills trello/commenting", "skills inbox/triage");

        let home = tempfile::tempdir().expect("tempdir");
        let prior = swap_afkd_home(Some(&home.path().display().to_string()), None);
        let reqs = gather_with(&providers, &src);
        restore_home(prior);

        assert!(
            reqs.iter().any(|r| matches!(
                r,
                HostRequirement::Executable { program, .. } if program == "afkd-no-such-tool"
            )),
            "the plugin skill's declared executable is probed: {reqs:?}"
        );
    }

    #[test]
    fn a_skill_requirement_names_each_distinct_tier_once() {
        // The two physical roots COINCIDE when `$AFKD_HOME` is pointed at a service's
        // OWN project `.afkd/` directory — the flat override (ADR-0075) landing on
        // ADR-0019's namespace, so root 1 (`<work_dir>/.afkd/skills`) and root 2
        // (`<config dir>/skills`) are one path. The declared candidates dedupe, so the
        // not-ready reason names each tier once rather than listing the same path twice;
        // with distinct roots both are still named, because a reader has to know where
        // to put the skill.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let work = tempfile::tempdir().expect("tempdir");
        let afkd_home = work.path().join(".afkd");
        let coincident = unbundled_skill_src(work.path());
        let elsewhere = tempfile::tempdir().expect("tempdir");
        let distinct = unbundled_skill_src(elsewhere.path());

        let prior = swap_afkd_home(Some(&afkd_home.display().to_string()), None);
        let coincident = skill_findings(&gather_for(&coincident));
        let distinct = skill_findings(&gather_for(&distinct));
        restore_home(prior);

        let manifest = afkd_home
            .join("skills/trello/commenting/SKILL.md")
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
        let report = validate_report(&path, &ProviderRegistry::builtin());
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
        let prep = skill_prep_for(&config.services[0], &ProviderRegistry::builtin());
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
        let err =
            doctor(&path, &ProviderRegistry::builtin()).expect_err("invalid config short-circuits");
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
        let report = doctor(&path, &ProviderRegistry::builtin()).expect("a valid config probes");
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
        let report = doctor(&path, &ProviderRegistry::builtin()).expect("a valid config probes");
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
            &ProviderRegistry::builtin(),
            &cfg,
            &process_groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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

    /// Set one env var to `val` (or remove it when `None`).
    fn set_or_remove(key: &str, val: Option<&str>) {
        match val {
            Some(v) => unsafe { std::env::set_var(key, v) },
            None => unsafe { std::env::remove_var(key) },
        }
    }

    /// Save all four anchors, **clear** all four, then apply `set` — so every test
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

    /// Point `$HOME` at `val` (or leave it unset when `None`) with every other anchor
    /// cleared, so a stray `$AFKD_HOME`/`$XDG_*` in the developer's environment cannot
    /// perturb a `$HOME`-based assertion. (For the override case use
    /// [`swap_afkd_home`].)
    fn swap_home(val: Option<&str>) -> HomeEnv {
        swap_anchors(&val.map(|v| ("HOME", v)).into_iter().collect::<Vec<_>>())
    }

    /// Set `$AFKD_HOME` to `afkd` and `$HOME` to `home` (each left unset when `None`),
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
                Some(v) => unsafe { std::env::set_var(var, v) },
                None => unsafe { std::env::remove_var(var) },
            }
        }
    }

    // --- ADR-0075: the two per-family anchors and their four-step precedence ----

    /// Both of afkd's directories at once, for the tests below: a family that wrongly
    /// falls through to another anchor shows up as a *changed sibling*, not just a
    /// wrong self, which is what keeps these assertions non-vacuous.
    fn all_families() -> (Option<PathBuf>, Option<PathBuf>) {
        (paths::config_dir(), paths::state_dir())
    }

    #[test]
    fn families_default_to_the_xdg_home_relative_dirs() {
        // ADR-0075 step 3: with only `$HOME` set, each family takes the XDG spec's own
        // default with afkd's leaf appended — and no `.afkd` anywhere.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_home(Some("/home/tester"));
        let (config, state) = all_families();
        restore_home(prior);
        assert_eq!(config, Some(PathBuf::from("/home/tester/.config/afkd")));
        assert_eq!(state, Some(PathBuf::from("/home/tester/.local/state/afkd")));
    }

    #[test]
    fn afkd_home_collapses_both_families_verbatim() {
        // ADR-0075 step 1: `$AFKD_HOME` names afkd's directory ITSELF, so both
        // families collapse into it — used verbatim, with no `afkd` leaf and no
        // nested dot-directory. This is the flat shape the packaged unit and the
        // parallel e2e suite rely on.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(Some("/srv/x"), None);
        let (config, state) = all_families();
        restore_home(prior);
        assert_eq!(config, Some(PathBuf::from("/srv/x")));
        assert_eq!(state, Some(PathBuf::from("/srv/x")));
    }

    #[test]
    fn afkd_home_wins_over_xdg_and_home() {
        // ADR-0075 step 1: with all four vars set, `$AFKD_HOME` wins outright —
        // over each family's own `$XDG_*_HOME` as well as over `$HOME`.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_anchors(&[
            ("AFKD_HOME", "/srv/x"),
            ("XDG_CONFIG_HOME", "/xdg/c"),
            ("XDG_STATE_HOME", "/xdg/s"),
            ("HOME", "/home/tester"),
        ]);
        let (config, state) = all_families();
        restore_home(prior);
        assert_eq!(config, Some(PathBuf::from("/srv/x")));
        assert_eq!(state, Some(PathBuf::from("/srv/x")));
    }

    #[test]
    fn afkd_home_relative_counts_as_unset() {
        // ADR-0075 step 1: the override must be ABSOLUTE. A relative value is no anchor
        // — it falls through to `$HOME` rather than minting a tree in the CWD (the same
        // defensive rule the blank check applies, and what the XDG vars require).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(Some("relative/afkd"), Some("/home/tester"));
        let (config, state) = all_families();
        restore_home(prior);
        assert_eq!(config, Some(PathBuf::from("/home/tester/.config/afkd")));
        assert_eq!(state, Some(PathBuf::from("/home/tester/.local/state/afkd")));
    }

    #[test]
    fn afkd_home_blank_falls_back_to_home() {
        // ADR-0075: an empty/whitespace-only `$AFKD_HOME` counts as UNSET, so the
        // anchor falls back (the override does not shadow with a blank).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(Some("   "), Some("/home/tester"));
        let (config, _) = all_families();
        restore_home(prior);
        assert_eq!(config, Some(PathBuf::from("/home/tester/.config/afkd")));
    }

    #[test]
    fn xdg_config_home_relocates_only_the_config_family() {
        // ADR-0075 step 2: each `$XDG_*_HOME` moves ITS OWN family (appending the
        // `afkd` leaf) and leaves the other `$HOME`-derived. Asserting the sibling did
        // NOT move is what would catch a resolver reading one var for both.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_anchors(&[("XDG_CONFIG_HOME", "/xdg/c"), ("HOME", "/home/tester")]);
        let (config, state) = all_families();
        restore_home(prior);
        assert_eq!(config, Some(PathBuf::from("/xdg/c/afkd")));
        assert_eq!(state, Some(PathBuf::from("/home/tester/.local/state/afkd")));
    }

    #[test]
    fn xdg_state_home_relocates_only_the_state_family() {
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_anchors(&[("XDG_STATE_HOME", "/xdg/s"), ("HOME", "/home/tester")]);
        let (config, state) = all_families();
        restore_home(prior);
        assert_eq!(config, Some(PathBuf::from("/home/tester/.config/afkd")));
        assert_eq!(state, Some(PathBuf::from("/xdg/s/afkd")));
    }

    #[test]
    fn xdg_var_relative_counts_as_unset() {
        // ADR-0075 step 2: the XDG spec requires an absolute value; a relative one
        // is ignored exactly as an unset one is, so the family falls back to `$HOME`.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_anchors(&[("XDG_STATE_HOME", "xdg/s"), ("HOME", "/home/tester")]);
        let (_, state) = all_families();
        restore_home(prior);
        assert_eq!(state, Some(PathBuf::from("/home/tester/.local/state/afkd")));
    }

    #[test]
    fn xdg_var_blank_counts_as_unset() {
        // ADR-0075: blank is unset, for the XDG vars exactly as for the other two.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_anchors(&[("XDG_STATE_HOME", "  \t "), ("HOME", "/home/tester")]);
        let (_, state) = all_families();
        restore_home(prior);
        assert_eq!(state, Some(PathBuf::from("/home/tester/.local/state/afkd")));
    }

    #[test]
    fn every_family_is_none_when_home_is_blank_and_nothing_else_is_set() {
        // ADR-0075 step 4: an empty/whitespace-only `$HOME` with no other anchor is no
        // anchor at all — `None`, NOT a relative tree dropped into the CWD.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(None, Some(""));
        let got = all_families();
        restore_home(prior);
        assert_eq!(got, (None, None));
    }

    #[test]
    fn every_family_is_none_when_no_anchor_is_set() {
        // ADR-0075 step 4: nothing set ⇒ no directory ⇒ `None` for both (the fatal
        // case the bootstrap/default-config/lock turn into a structured `HomeUnset`).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_anchors(&[]);
        let got = all_families();
        restore_home(prior);
        assert_eq!(got, (None, None));
    }

    #[test]
    fn default_config_path_is_the_config_dir_afkd_conf() {
        // ADR-0075: with `$HOME` set (and nothing else), the default resolves to the
        // absolute `$HOME/.config/afkd/afkd.conf` — the config family, `afkd.conf`
        // keeping its stem. `swap_home` clears the other three so the developer's env
        // cannot perturb it.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_home(Some("/home/tester"));
        let got = default_config_path().expect("HOME set ⇒ a default path");
        restore_home(prior);
        assert_eq!(got, PathBuf::from("/home/tester/.config/afkd/afkd.conf"));
    }

    #[test]
    fn default_config_path_uses_xdg_config_home_when_set() {
        // ADR-0075 step 2: `$XDG_CONFIG_HOME` relocates the main config, leaf included.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_anchors(&[("XDG_CONFIG_HOME", "/xdg/c"), ("HOME", "/home/tester")]);
        let got = default_config_path().expect("XDG_CONFIG_HOME set ⇒ a default path");
        restore_home(prior);
        assert_eq!(got, PathBuf::from("/xdg/c/afkd/afkd.conf"));
    }

    #[test]
    fn default_config_path_uses_afkd_home_when_set() {
        // ADR-0075 step 1: `$AFKD_HOME` anchors the default config **verbatim** —
        // `$AFKD_HOME/afkd.conf`, no `.afkd` and no `afkd` leaf — overriding `$HOME`.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(Some("/var/lib/afkd"), Some("/home/tester"));
        let got = default_config_path().expect("AFKD_HOME set ⇒ a default path");
        restore_home(prior);
        assert_eq!(got, PathBuf::from("/var/lib/afkd/afkd.conf"));
    }

    #[test]
    fn every_state_file_resolves_under_the_state_dir() {
        // ADR-0059/0065/0067, ADR-0075: all seven per-daemon state leaves resolve
        // under afkd's **state** directory and nowhere else. Three of them (`claims.json`,
        // `codex-sessions.json`, `due.json`) are only materialised by a real forge claim /
        // codex conversation / `catch_up` timer, so this is where their *placement* is
        // pinned — the e2e suite observes the four that always land. The run corpus is
        // the eighth tenant of this directory; it hangs off `runs_base`, not a leaf
        // resolver, so the two tests below pin it moving *with* these files.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_home(Some("/home/tester"));
        let resolved = vec![
            ("lock", acquire_state_leaf(paths::RUN_LOCK_FILENAME)),
            ("status.json", status_file_path().ok()),
            ("claims.json", claim_journal_path().ok()),
            ("due.json", due_journal_path().ok()),
            ("codex-sessions.json", codex_sessions_path().ok()),
            ("sock", socket_path().ok()),
            ("daemon.log", acquire_state_leaf(paths::DAEMON_LOG_FILENAME)),
        ];
        restore_home(prior);
        for (leaf, path) in resolved {
            assert_eq!(
                path,
                Some(PathBuf::from("/home/tester/.local/state/afkd").join(leaf)),
                "`{leaf}` must resolve under the state directory"
            );
        }
    }

    /// The state-dir path of a leaf whose resolver is not a standalone `pub fn` (the run
    /// lock's and the daemon log's are joined at their use site), so the test above can
    /// assert all seven through one shape.
    fn acquire_state_leaf(leaf: &str) -> Option<PathBuf> {
        Some(paths::state_dir()?.join(leaf))
    }

    #[test]
    fn xdg_state_home_moves_the_run_corpus_with_the_state_files() {
        // ADR-0075 corrected: the corpus is state, so ONE anchor relocates the whole
        // family — lock, socket, status, both journals, the codex map, the daemon log
        // **and** `runs/` — together. Asserted in one test because "together" is the
        // property; the config dir staying `$HOME`-derived is the sibling check that
        // keeps it from passing on a resolver that reads one var for everything.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_anchors(&[("XDG_STATE_HOME", "/xdg/s"), ("HOME", "/home/tester")]);
        let leaves = vec![
            ("lock", acquire_state_leaf(paths::RUN_LOCK_FILENAME)),
            ("status.json", status_file_path().ok()),
            ("claims.json", claim_journal_path().ok()),
            ("due.json", due_journal_path().ok()),
            ("codex-sessions.json", codex_sessions_path().ok()),
            ("sock", socket_path().ok()),
            ("daemon.log", acquire_state_leaf(paths::DAEMON_LOG_FILENAME)),
        ];
        let cfg = load_src("service alpha {\n  trigger none\n  run { run_cmd \"true\" }\n}\n");
        let corpus = scratch_root(&cfg, &cfg.services[0]);
        let config = paths::config_dir();
        restore_home(prior);
        for (leaf, path) in leaves {
            assert_eq!(
                path,
                Some(PathBuf::from("/xdg/s/afkd").join(leaf)),
                "`{leaf}` moves with $XDG_STATE_HOME"
            );
        }
        assert_eq!(
            corpus,
            PathBuf::from("/xdg/s/afkd/runs/alpha"),
            "the run corpus moves with the state files, not on its own anchor"
        );
        assert_eq!(
            config,
            Some(PathBuf::from("/home/tester/.config/afkd")),
            "the config family stays put"
        );
    }

    #[test]
    fn afkd_home_puts_the_state_files_and_the_run_corpus_flat() {
        // ADR-0075 step 1: `$AFKD_HOME` is afkd's directory itself, so the corpus
        // lands flat beside the state files — `/srv/x/runs`, with no `afkd` leaf and no
        // nested dot-directory. This is the shape the packaged unit's `StateDirectory`
        // and the parallel e2e suite depend on.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(Some("/srv/x"), Some("/home/tester"));
        let cfg = load_src("service alpha {\n  trigger none\n  run { run_cmd \"true\" }\n}\n");
        let sock = socket_path().ok();
        let corpus = scratch_root(&cfg, &cfg.services[0]);
        restore_home(prior);
        assert_eq!(sock, Some(PathBuf::from("/srv/x/sock")));
        assert_eq!(corpus, PathBuf::from("/srv/x/runs/alpha"));
    }

    #[test]
    fn default_config_path_errors_when_no_anchor_is_set() {
        // ADR-0020 §2/§7, ADR-0075 step 4: no anchor ⇒ nothing to anchor the default ⇒
        // the app-owned, structured `DefaultConfigPathError::HomeUnset` fault (which the
        // CLI renders through the config banner ⇒ exit 1), never a silent relative
        // fall-back. The fault lives here in the app, not the `$HOME`-blind config core.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_home(None);
        let err = default_config_path().expect_err("no anchor ⇒ an error");
        restore_home(prior);
        assert!(
            matches!(
                err,
                DefaultConfigPathError::HomeUnset {
                    family: Family::Config
                }
            ),
            "{err:?}"
        );
        // The message names all three anchors for that family (ADR-0075) so the operator
        // knows what to set, and names the directory that could not be resolved.
        let message = err.to_string();
        assert!(message.contains("$AFKD_HOME"), "{message}");
        assert!(message.contains("$XDG_CONFIG_HOME"), "{message}");
        assert!(message.contains("$HOME"), "{message}");
        assert!(
            message.contains("afkd's config directory (~/.config/afkd)"),
            "names the directory it failed to resolve: {message}"
        );
    }

    #[test]
    fn every_home_unset_fault_names_its_directory_and_afkd_home_as_afkds_own() {
        // All five `HomeUnset` faults render the SAME opening — the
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
                "unpack-skills",
                UnpackSkillsError::HomeUnset.to_string(),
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
                TraceReadError::HomeUnset.to_string(),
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
        // Each still says what afkd was about to do, so the five are distinguishable.
        assert!(BootstrapError::HomeUnset
            .to_string()
            .ends_with(" to seed it"));
        assert!(InstanceLockError::HomeUnset
            .to_string()
            .ends_with(" to lock"));
        assert!(UnpackSkillsError::HomeUnset
            .to_string()
            .ends_with(" to unpack the bundled skills into its skills/"));
        assert!(TraceReadError::HomeUnset
            .to_string()
            .contains(" to resolve a run under its runs/"));
    }

    // --- ADR-0020 §3/§4: the first-run bootstrap --------------------------------

    use std::os::unix::fs::PermissionsExt;

    /// The seeded paths beneath a bootstrapped temp `$HOME`, for assertions
    /// (ADR-0062 amendment, ADR-0075: the config — the persistent `skills_system`
    /// reconcile tier is retired, and the user `skills/` tier is not created either,
    /// §13). All three hang off the **config** family; nothing here touches the state
    /// directory, which the bootstrap must not create.
    struct AfkdPaths {
        config_dir: PathBuf,
        /// The user tier `~/.config/afkd/skills` — never created by the bootstrap.
        skills: PathBuf,
        config: PathBuf,
    }

    fn afkd_paths(home: &Path) -> AfkdPaths {
        let config_dir = config_dir_in(home);
        let skills = config_dir.join(SKILLS_SUBDIR_LEAF);
        let config = config_dir.join("afkd.conf");
        AfkdPaths {
            config_dir,
            skills,
            config,
        }
    }

    #[test]
    fn bootstrap_into_fresh_home_seeds_config_and_no_skills_tier() {
        // ADR-0062 §13, ADR-0075: a fresh home gets the config directory and the
        // embedded config template — but NOT the user `skills/` tier (a
        // permanently-empty dir until something puts content there), no `skills_system`
        // tier or marker (that reconcile apparatus is retired; bundled skills come from
        // the binary), and no state directory (its own writers make that).
        let home = tempfile::TempDir::new().expect("tempdir");
        let p = afkd_paths(home.path());
        bootstrap_into(&p.config_dir).expect("fresh bootstrap succeeds");

        assert!(p.config_dir.is_dir(), "the ~/.config/afkd/ tree exists");
        assert!(
            !p.skills.exists(),
            "the ~/.config/afkd/skills/ tier is not created by the bootstrap"
        );
        // No system tier is created any more.
        assert!(
            !p.config_dir.join("skills_system").exists(),
            "the retired skills_system tier is not created"
        );
        // Nor the state family, nor the retired dotfolder — the bootstrap seeds config only.
        for other in [".local/state/afkd", ".afkd"] {
            assert!(
                !home.path().join(other).exists(),
                "the bootstrap creates only the config family, not {other}"
            );
        }

        // The seeded config is the embedded template, and it parses + validates
        // (the same structural pass `validate` makes).
        assert!(p.config.is_file(), "the config was seeded");
        assert_eq!(
            std::fs::read_to_string(&p.config).expect("read config"),
            CONFIG_TEMPLATE,
            "the seeded config is the embedded template verbatim"
        );
        validate(&p.config, &ProviderRegistry::builtin()).expect("the seeded template validates");
    }

    #[test]
    fn bootstrap_into_is_idempotent() {
        // ADR-0062 amendment/§13: a second bootstrap on a seeded home is a no-op —
        // the config is untouched and the `skills/` tier stays absent (it is never
        // created, let alone seeded).
        let home = tempfile::TempDir::new().expect("tempdir");
        let p = afkd_paths(home.path());
        bootstrap_into(&p.config_dir).expect("first bootstrap");

        let config_before = std::fs::read_to_string(&p.config).expect("read config");

        bootstrap_into(&p.config_dir).expect("second bootstrap is a no-op");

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
        // ADR-0062 §13: the user's `rm -rf ~/.config/afkd/skills` sticks. Bootstrap,
        // plant a tier the way `afkd unpack-skills`/the user would, delete it, bootstrap
        // again — it stays gone (and the config is still there, proving the second
        // bootstrap really ran rather than the assertion passing vacuously).
        let home = tempfile::TempDir::new().expect("tempdir");
        let p = afkd_paths(home.path());
        bootstrap_into(&p.config_dir).expect("first bootstrap");

        std::fs::create_dir_all(p.skills.join("mine")).expect("plant a tier");
        std::fs::remove_dir_all(&p.skills).expect("the user deletes the tier");

        bootstrap_into(&p.config_dir).expect("second bootstrap");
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
        std::fs::create_dir_all(&p.config_dir).expect("mk the config dir");
        let sentinel = "# my own edited config\n";
        std::fs::write(&p.config, sentinel).expect("pre-write config");

        bootstrap_into(&p.config_dir).expect("bootstrap over an existing config");
        assert_eq!(
            std::fs::read_to_string(&p.config).expect("read config"),
            sentinel,
            "the user's config is untouched"
        );
    }

    #[test]
    fn bootstrap_never_writes_the_user_skills_tier() {
        // ADR-0062 §3: bootstrap never seeds or overwrites the override tier
        // (`~/.config/afkd/skills`) — a hand-made tier is now the only way it comes to exist
        // (§13). A user file planted there is byte-identical afterwards, and bootstrap
        // adds nothing else under it (only the planted dir).
        let home = tempfile::TempDir::new().expect("tempdir");
        let p = afkd_paths(home.path());
        let mine = p.skills.join("mine");
        std::fs::create_dir_all(&mine).expect("pre-create user skill dir");
        let sentinel = mine.join("SKILL.md");
        std::fs::write(&sentinel, "do not touch").expect("pre-write sentinel");

        bootstrap_into(&p.config_dir).expect("bootstrap over an existing user skill dir");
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
        // carrying the path. Here the config dir's slot is blocked by a *file*, so
        // `create_dir_all(<config dir>)` fails with a path-bearing error.
        let home = tempfile::TempDir::new().expect("tempdir");
        let p = afkd_paths(home.path());
        std::fs::create_dir_all(home.path().join(".config")).expect("mk ~/.config");
        std::fs::write(&p.config_dir, "i am a file, not a dir")
            .expect("block the config dir with a file");

        let err = bootstrap_into(&p.config_dir).expect_err("bootstrap must fail");
        match err {
            BootstrapError::Io { path, .. } => {
                assert!(
                    path.starts_with(&p.config_dir),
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
            path: PathBuf::from("/some/where/.config/afkd"),
            source: std::io::Error::other("boom"),
        };
        let message = err.to_string();
        assert!(message.contains("/some/where/.config/afkd"), "{message}");
        assert!(message.contains("boom"), "{message}");
    }

    #[test]
    fn bootstrap_home_errors_when_no_anchor_is_set() {
        // ADR-0020 §2/§3, ADR-0075: the public wrapper resolves the real config dir; no
        // anchor ⇒ the structured `BootstrapError::HomeUnset` (rendered through the
        // config banner).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_home(None);
        let err = bootstrap_home().expect_err("no anchor ⇒ an error");
        restore_home(prior);
        assert!(matches!(err, BootstrapError::HomeUnset), "{err:?}");
        let message = err.to_string();
        assert!(message.contains("$AFKD_HOME"), "{message}");
        assert!(message.contains("$XDG_CONFIG_HOME"), "{message}");
        assert!(message.contains("$HOME"), "{message}");
    }

    #[test]
    fn bootstrap_home_wrapper_seeds_the_real_home() {
        // ADR-0020 §3, ADR-0075: the thin wrapper resolves `$HOME` and delegates to
        // `bootstrap_into` — pointed at a temp `$HOME` it seeds `~/.config/afkd/afkd.conf`
        // there, proving the real-`$HOME` shim is wired (never the developer's home).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let home = tempfile::TempDir::new().expect("tempdir");
        let prior = swap_home(home.path().to_str());
        let result = bootstrap_home();
        restore_home(prior);
        result.expect("bootstrap_home seeds the (temp) real home");
        assert!(
            config_dir_in(home.path()).join("afkd.conf").is_file(),
            "the wrapper seeded the temp $HOME's config dir"
        );
        assert!(
            !home.path().join(".afkd").exists(),
            "no dotfolder is created anywhere"
        );
    }

    #[test]
    fn bootstrap_home_seeds_the_afkd_home_override() {
        // ADR-0075: the wrapper resolves through `config_dir`, so `$AFKD_HOME` (winning
        // over `$HOME`) is the seeded directory — flat, with no leaf. Point `$AFKD_HOME`
        // at one temp dir and `$HOME` at a DIFFERENT one, then prove ONLY the override
        // is seeded.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let override_home = tempfile::TempDir::new().expect("tempdir");
        let other_home = tempfile::TempDir::new().expect("tempdir");
        let prior = swap_afkd_home(override_home.path().to_str(), other_home.path().to_str());
        let result = bootstrap_home();
        restore_home(prior);
        result.expect("bootstrap_home seeds the AFKD_HOME-resolved directory");
        assert!(
            override_home.path().join("afkd.conf").is_file(),
            "the override directory ($AFKD_HOME) was seeded, flat"
        );
        assert!(
            !override_home.path().join(".afkd").exists(),
            "no dot-directory is nested inside $AFKD_HOME"
        );
        assert!(
            !config_dir_in(other_home.path()).exists(),
            "$HOME was NOT seeded when the override wins"
        );
    }

    // --- ADR-0062 amendment: `afkd unpack-skills` --------------------------------

    #[test]
    fn unpack_skills_writes_every_bundled_skill_into_a_fresh_tier() {
        // Into an absent `~/.config/afkd/skills`, `unpack_skills` writes every bundled skill —
        // manifest present, helper scripts executable (§4) — and reports the dest +
        // count. This is the explicit ownership path that replaced the reconcile tier.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let home = tempfile::TempDir::new().expect("tempdir");
        let prior = swap_home(home.path().to_str());
        let report = unpack_skills();
        restore_home(prior);

        let report = report.expect("unpack into a fresh home succeeds");
        let skills = user_skills_in(home.path());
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
        // An empty `~/.config/afkd/skills` (one the user made, or left behind after
        // clearing it out) is a valid target — git-clone semantics only refuse a
        // NON-empty dir.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let home = tempfile::TempDir::new().expect("tempdir");
        std::fs::create_dir_all(user_skills_in(home.path())).expect("pre-create empty skills tier");
        let prior = swap_home(home.path().to_str());
        let report = unpack_skills();
        restore_home(prior);

        let report = report.expect("unpack into an empty tier succeeds");
        assert!(report.count > 0);
        assert!(user_skills_in(home.path())
            .join("trello")
            .join("SKILL.md")
            .is_file());
    }

    #[test]
    fn unpack_skills_refuses_a_non_empty_tier() {
        // git-clone semantics: a `~/.config/afkd/skills` holding any entry is refused
        // with `TargetNotEmpty`, and the pre-existing content is left untouched.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let home = tempfile::TempDir::new().expect("tempdir");
        let skills = user_skills_in(home.path());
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

    /// A shared-lane config: one declaration reached three ways — bare from inside its
    /// own namespace, qualified from outside, and qualified with no bag at all —
    /// carrying all three levels between them. `validate` stores every reference
    /// resolved, so the app must key its registry on one string and hand all three
    /// services one slot while each keeps its own level.
    const SHARED_LANE_CONFIG: &str = r#"
        queue ops::heavy
        service ops::a {
          work_dir "/repo"
          queue heavy { priority high }
          trigger interval { every "1s" }
          run { run_cmd "true" }
        }
        service b {
          work_dir "/repo"
          queue ops::heavy { priority low }
          trigger interval { every "1s" }
          run { run_cmd "true" }
        }
        service plain {
          work_dir "/repo"
          queue ops::heavy
          trigger interval { every "1s" }
          run { run_cmd "true" }
        }
        service unqueued {
          work_dir "/repo"
          trigger interval { every "1s" }
          run { run_cmd "true" }
        }
    "#;

    #[test]
    fn a_bare_and_a_qualified_queue_reference_share_one_slot() {
        // The namespace walk resolving both
        // spellings to `ops::heavy` is only worth anything if the two services then
        // land on the same `Arc<QueueSlot>` — pointer identity is the exclusion. This
        // is the trap the `in_sandbox` registry still falls into (it resolves at load
        // and then looks the *written* name up literally at run time); the queue must
        // not repeat it.
        let path = temp_config("shared-lane", SHARED_LANE_CONFIG);
        let config = load(&path).expect("loads");
        let services = build_services(
            &ProviderRegistry::builtin(),
            &config,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            None,
            None,
            LogFormat::Console,
        )
        .expect("builds");

        let slot_of = |name: &str| {
            services
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("no service `{name}`"))
                .queue
                .clone()
        };
        let bare = slot_of("ops::a").expect("`ops::a` names a lane");
        let qualified = slot_of("b").expect("`b` names a lane");
        assert!(
            Arc::ptr_eq(bare.slot(), qualified.slot()),
            "a bare and a qualified reference to one queue must be one lane"
        );
        assert!(
            slot_of("unqueued").is_none(),
            "a service naming no queue must carry no lane"
        );
    }

    #[test]
    fn each_service_carries_its_own_level_onto_the_one_shared_lane() {
        // The level survives load → build and lands on the `Lane` the engine gates
        // on, *without* splitting the lane. The registry is keyed on the resolved name
        // alone, so `high`, `low` and a bag-less `normal` are three places in one line —
        // which is the only arrangement in which a priority means anything at all.
        let path = temp_config("levelled-lane", SHARED_LANE_CONFIG);
        let config = load(&path).expect("loads");
        let services = build_services(
            &ProviderRegistry::builtin(),
            &config,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
        for (name, expected) in [
            ("ops::a", QueuePriority::High),
            ("b", QueuePriority::Low),
            ("plain", QueuePriority::Normal),
        ] {
            let lane = lane_of(name);
            assert_eq!(lane.priority(), expected, "`{name}`'s level");
            assert_eq!(lane.name(), "ops::heavy", "`{name}`'s lane");
            assert!(
                Arc::ptr_eq(lane.slot(), lane_of("ops::a").slot()),
                "`{name}` was given a lane of its own instead of the shared one"
            );
        }
    }

    /// [`SHARED_LANE_CONFIG`] with the lane declared three fires wide — the same three
    /// services, the same levels, so the only difference is the declaration's bag.
    const WIDE_LANE_CONFIG: &str = r#"
        queue ops::heavy { parallelism 3 }
        service ops::a {
          work_dir "/repo"
          queue heavy { priority high }
          trigger interval { every "1s" }
          run { run_cmd "true" }
        }
        service b {
          work_dir "/repo"
          queue ops::heavy { priority low }
          trigger interval { every "1s" }
          run { run_cmd "true" }
        }
        service plain {
          work_dir "/repo"
          queue ops::heavy
          trigger interval { every "1s" }
          run { run_cmd "true" }
        }
    "#;

    #[test]
    fn build_services_does_not_move_a_live_lane_but_build_first_applies_it() {
        // Where the declared width is applied, pinned as a seam rather than as a value.
        // `build_reload` builds against the **retained** registry, so applying inside the
        // build would move a live lane for a reload that is later refused or that fails
        // to load — which is exactly the "a failed or refused reload leaves the lane
        // alone" half of the contract, proved structurally: the only two appliers are
        // `build_first` and the reload's applied arm.
        let path = temp_config("wide-lane", WIDE_LANE_CONFIG);
        let config = load(&path).expect("loads");

        let retained = QueueRegistry::new();
        build_services(
            &ProviderRegistry::builtin(),
            &config,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &retained,
            None,
            None,
            LogFormat::Console,
        )
        .expect("builds");
        assert_eq!(
            retained.slot("ops::heavy").parallelism(),
            1,
            "a build moved a live lane"
        );

        let queues = match build_first(
            &ProviderRegistry::builtin(),
            &config,
            None,
            None,
            LogFormat::Console,
        )
        .expect("first build")
        {
            FirstBuild::Ready { queues, .. } => queues,
            FirstBuild::Refused(why) => panic!("unexpected refusal: {why}"),
        };
        assert_eq!(
            queues.slot("ops::heavy").parallelism(),
            3,
            "boot never applied the declared width"
        );
    }

    #[test]
    fn a_cold_reload_reuses_the_same_queue_slot() {
        // The registry is retained across generations exactly as `active_runs` and
        // the chokepoint are. A second registry would mint a second `ops::heavy`, and
        // the reloaded service would run alongside the very service it declared it must
        // never overlap — so the property asserted is pointer identity, not a race.
        let path = temp_config("reload-lane", SHARED_LANE_CONFIG);
        let config = load(&path).expect("loads");
        let (queues, first) = match build_first(
            &ProviderRegistry::builtin(),
            &config,
            None,
            None,
            LogFormat::Console,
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
            .find(|s| s.name == "ops::a")
            .and_then(|s| s.queue.clone())
            .expect("`ops::a` names a lane");

        let reloaded = match build_reload(
            &ProviderRegistry::builtin(),
            &path,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &queues,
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
    fn build_reload_is_ready_for_a_valid_edited_tree() {
        // A well-formed, unconfined reload builds Ready through the same construction
        // path `run`/`validate` take, against the retained (no-confiner) chokepoint.
        let path = temp_config(
            "ready",
            r#"service s { work_dir "/repo"; trigger interval { every "1s" } run { run_cmd "true" } }"#,
        );
        let groups = ChildProcessGroups::new();
        match build_reload(
            &ProviderRegistry::builtin(),
            &path,
            &groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &path,
            &groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &path,
            &groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &path,
            &groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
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
            &ProviderRegistry::builtin(),
            &path,
            &groups,
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            None,
            None,
            LogFormat::Console,
        ) {
            Err(ConfigError::UnknownKind { role, .. }) => assert_eq!(role, "trigger"),
            Err(other) => panic!("unexpected error kind: {other:?}"),
            Ok(_) => panic!("a malformed reload must surface a ConfigError, not build"),
        }
    }

    // --- ADR-0082: kinds resolved from an installed plugin manifest ---------------

    /// A realistic provider manifest for the wiring tests: a forge-shaped trigger with a
    /// required credential, a repeatable filter, a duration-typed poll interval and a host
    /// tool, plus a worker kind with its own duration key and tool.
    fn plugin_manifest() -> &'static str {
        r#"
name = "linear"
version = "0.3.1"
proto = 1
shape = "provider"
source = "https://github.com/example/afkd-linear"
exec = "afkd-linear"

[[trigger]]
kind = "linear"
settings = ["api_key", "team", "poll_interval", "label"]
required = ["api_key", "team"]
repeatable = ["label"]
durations = ["poll_interval"]
[[trigger.requires]]
executable = "linear-cli"
probe_args = ["--version"]

[[worker]]
kind = "linear-bot"
settings = ["model", "think_time"]
durations = ["think_time"]
[[worker.requires]]
executable = "linear-bot"
probe_args = ["--version"]
"#
    }

    /// Plant `manifest` as `<root>/<name>/afkd-plugin.toml` and return the registry that
    /// discovers it — **passed as an argument** to every build below, never discovered
    /// inside one. That is the whole point of the `providers` parameter: no `ENV_LOCK`, no
    /// anchor swap, and no read of the developer's own `~/.config/afkd/plugins`.
    fn registry_with(root: &Path, name: &str, manifest: &str) -> ProviderRegistry {
        plant_manifest(root, name, manifest);
        registry_over(root)
    }

    /// Plant `manifest` as `<root>/<name>/afkd-plugin.toml`, creating the plugin's (or its
    /// scope's) directories — the half of [`registry_with`] a test repeats when it plants
    /// more than one plugin under the same root.
    fn plant_manifest(root: &Path, name: &str, manifest: &str) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("plugin dir");
        std::fs::write(dir.join(plugins::MANIFEST_FILENAME), manifest).expect("manifest");
    }

    /// The registry that discovers whatever is planted under `root` — the real discovery
    /// walk, so a fixture is held to exactly the rules a placed plugin is.
    fn registry_over(root: &Path) -> ProviderRegistry {
        let builtin = ProviderRegistry::builtin();
        let (plugins, faults) = plugins::Plugins::load_from(
            root,
            plugins::Builtins {
                triggers: &builtin.trigger_kinds(),
                workers: &builtin.worker_kinds(),
            },
        );
        assert!(faults.is_empty(), "fixture manifest is broken: {faults:?}");
        ProviderRegistry::with_plugins(plugins)
    }

    /// The fixture registry over a fresh tempdir, with the realistic `linear` manifest.
    /// The `TempDir` is returned so the caller keeps the root alive.
    fn linear_registry() -> (tempfile::TempDir, ProviderRegistry) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry_with(tmp.path(), "linear", plugin_manifest());
        (tmp, providers)
    }

    /// A config naming the plugin trigger kind, with `body` as its settings block.
    fn linear_config(body: &str) -> String {
        format!(
            r#"
            agent coder {{ worker claude {{ }} }}
            service cards {{
              trigger linear {{
            {body}
              }}
              run {{ run_agent coder {{ prompt "hi" }} }}
            }}
            "#
        )
    }

    /// The `plugin` block's two validation seams cannot drift: what `validate` cards,
    /// the **run** path refuses too.
    ///
    /// `collect_wiring_errors` accumulates — four bad blocks card as four — while
    /// `build_selected` takes the first and fails, so a config the surface refuses can
    /// never be the one the daemon comes up on.
    #[test]
    fn the_run_path_refuses_the_plugin_blocks_validate_cards() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry_with(tmp.path(), "linear", plugin_manifest());
        // Three independently-wrong blocks: one uninstalled, one naming the installed
        // **provider** (which takes no `plugin` block), and one scoped name — so the
        // accumulate half is asserted on more than a single fault.
        let src = "plugin nosuch { }\n\
                   plugin linear { api_key \"k\" }\n\
                   plugin @testplugs/webui { }\n\
                   service s { work_dir \"/repo\"\n  trigger none\n  run { run_cmd \"true\" } }\n";
        let config = load_src(src);

        // The `validate` seam: every block, in config order.
        let path = tmp.path().join("afkd.conf");
        std::fs::write(&path, src).expect("write the fixture config");
        let (findings, _warnings) = collect_wiring_errors(&providers, &config, &path);
        let plugin_faults: Vec<&ConfigError> = findings
            .iter()
            .map(|f| &f.error)
            .filter(|e| {
                matches!(
                    e,
                    ConfigError::UnknownPlugin { .. } | ConfigError::PluginNotCompanion { .. }
                )
            })
            .collect();
        assert_eq!(
            plugin_faults.len(),
            3,
            "the validate seam accumulates: {findings:?}"
        );

        // The run seam: the same config, first-`Err`, on the path a daemon actually takes.
        let err = build_services(
            &providers,
            &config,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            None,
            None,
            LogFormat::Console,
        )
        .err()
        .expect("the run path must refuse what validate cards");
        assert!(
            matches!(&err, ConfigError::UnknownPlugin { name, .. } if name == "nosuch"),
            "{err:?}"
        );

        // The control: with the blocks removed, the same registry and the same service
        // build clean — so the refusal is about the blocks and nothing else.
        let clean = load_src(
            "service s { work_dir \"/repo\"\n  trigger none\n  \
                              run { run_cmd \"true\" } }\n",
        );
        assert!(build_services(
            &providers,
            &clean,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            None,
            None,
            LogFormat::Console,
        )
        .is_ok());
    }

    #[test]
    fn a_plugin_trigger_kind_resolves_and_builds() {
        // The same config that is `UnknownKind` against the compiled-in
        // registry constructs against one that carries the manifest — and the negative
        // control is asserted in the same test, so the pass cannot be vacuous.
        let (_tmp, providers) = linear_registry();
        let src = linear_config(
            "    api_key \"lin_api_abc123\"\n    team \"media\"\n    poll_interval 2m",
        );
        let config = load_src(&src);
        let service = &config.services[0];
        let groups = ChildProcessGroups::new();

        let built = build_service_trigger(&providers, &config, service, &groups)
            .expect("the plugin kind resolves and constructs");
        assert!(
            built.provides_thread,
            "a plugin trigger claims a unit, so `@{{run:thread}}` resolves under it"
        );
        assert!(
            built.prepares_scratch,
            "the spine mints the attempt's scratch dir and writes the plugin's files into it"
        );
        assert!(built.warnings.is_empty());

        match build_service_trigger(&ProviderRegistry::builtin(), &config, service, &groups) {
            Err(ConfigError::UnknownKind { role, kind, .. }) => {
                assert_eq!((role.as_str(), kind.as_str()), ("trigger", "linear"));
            }
            Err(other) => panic!("expected an UnknownKind, got {other:?}"),
            Ok(_) => panic!("without the plugin the kind must still be unknown"),
        }
    }

    #[test]
    fn a_plugin_trigger_faults_at_drive_time_naming_the_plugin() {
        // The whole wiring, end to end at this seam: a plugin kind whose executable is not
        // there constructs fine — `doctor` builds through this path and a well-formed
        // config must not fail it — and then **faults** on its first beat with a sentence
        // naming the kind, the plugin and why. Never `Drained`: a service that quietly
        // drained would look healthy while doing nothing.
        let (_tmp, providers) = linear_registry();
        let src = linear_config("    api_key \"k\"\n    team \"media\"");
        let config = load_src(&src);
        let built = build_service_trigger(
            &providers,
            &config,
            &config.services[0],
            &ChildProcessGroups::new(),
        )
        .expect("constructs");
        // One tick that elapses, then an interrupted wait: the beat must be reached, and
        // the loop must end whatever the beat did, so this cannot hang.
        let outcome = built.trigger.drive(
            &afkd_engine::testutil::ScriptRunner::proceeding(),
            &afkd_engine::testutil::FakeClock::interrupting([afkd_engine::testutil::Tick::Elapsed]),
            &afkd_engine::sync::StopToken::new(),
        );
        match outcome {
            afkd_engine::trigger::DriveOutcome::Faulted(reason) => {
                assert!(
                    reason.starts_with(
                        "trigger kind `linear` is provided by plugin `linear`: \
                         its executable "
                    ) && reason.contains("could not be run"),
                    "the fault names the kind, the plugin and what went wrong: {reason}"
                );
            }
            other => panic!("a broken plugin trigger must fault, not drain: {other:?}"),
        }
    }

    #[test]
    fn a_plugin_worker_kind_routes_and_builds() {
        // Through the real router, with the negative control beside it.
        let (_tmp, providers) = linear_registry();
        let src = r#"
            agent bot { worker linear-bot { model "fast" think_time 30s } }
            service cards {
              trigger interval { }
              run { run_agent bot { prompt "hi" } }
            }
            "#;
        let config = load_src(src);
        let agents = resolved_agents(&config);
        let groups = ChildProcessGroups::new();

        let (_router, reqs, warns) =
            build_worker_router(&providers, &agents, &groups).expect("the plugin kind routes");
        assert!(warns.is_empty(), "a manifest declares no model catalogue");
        assert!(reqs.contains(&HostRequirement::Executable {
            program: "linear-bot".to_string(),
            probe_args: vec!["--version".to_string()],
        }));

        match build_worker_router(&ProviderRegistry::builtin(), &agents, &groups) {
            Err(ConfigError::UnknownKind { role, kind, .. }) => {
                assert_eq!((role.as_str(), kind.as_str()), ("worker", "linear-bot"));
            }
            Err(other) => panic!("expected an UnknownKind, got {other:?}"),
            Ok(_) => panic!("without the plugin the kind must still be unknown"),
        }
    }

    #[test]
    fn a_plugin_worker_runs_its_manifest_executable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry_with(tmp.path(), "linear", plugin_manifest());
        let exec = tmp.path().join("linear").join("afkd-linear");
        let seen = tmp.path().join("request.json");
        std::fs::write(
            &exec,
            format!(
                "#!/bin/sh\nhead -n 1 > '{}'\n\
                 printf '%s\\n' '{{\"outcome\":\"finished\",\"proto\":1,\"turns\":3,\"cost\":0.125,\"tokens\":45012}}'\n",
                seen.display()
            ),
        )
        .expect("write the plugin executable");
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let config = load_src(
            r#"
            agent bot { worker linear-bot { model "fast"; think_time 30s } }
            service cards {
              trigger interval { }
              run { run_agent bot { prompt "hi" } }
            }
            "#,
        );
        let agents = resolved_agents(&config);
        let (router, _reqs, _warns) =
            build_worker_router(&providers, &agents, &ChildProcessGroups::new()).expect("routes");
        let task = afkd_engine::worker::WorkerTask::new("bot", "linear-bot", "hi", tmp.path());
        assert_eq!(
            router.run(&task).expect("the plugin answers its task"),
            afkd_engine::worker::RunOutcome::Finished {
                turns: Some(3),
                cost: Some(0.125),
                tokens: Some(45012),
            }
        );
        // The agent's block was validated against the manifest AND delivered, rather than
        // validated and discarded — which is the only way a declared vocabulary means
        // anything to the plugin that declared it.
        let request: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&seen).expect("the request"))
                .expect("valid JSON");
        assert_eq!(
            request["settings"],
            serde_json::json!({"model": "fast", "think_time": "30s"})
        );

        // Without the manifest the kind is still unknown: nothing compiled in provides it.
        match build_worker_router(
            &ProviderRegistry::builtin(),
            &agents,
            &ChildProcessGroups::new(),
        ) {
            Err(ConfigError::UnknownKind { role, kind, .. }) => {
                assert_eq!((role.as_str(), kind.as_str()), ("worker", "linear-bot"));
            }
            Err(other) => panic!("expected an UnknownKind, got {other:?}"),
            Ok(_) => panic!("without the plugin the kind must still be unknown"),
        }
    }

    #[test]
    fn an_unknown_setting_in_a_plugin_block_is_an_invalid_setting() {
        // The same fault a built-in kind produces — the variant, the kind, the
        // offending key, its line, and `suggest::nearest`'s own "did you mean" tail. The
        // typo is one character from a DECLARED key, so the hint has to come from the
        // manifest's vocabulary rather than from anything compiled in.
        let (_tmp, providers) = linear_registry();
        let config = load_src(&linear_config(
            "    api_key \"k\"\n    team \"media\"\n    poll_intervl 2m",
        ));
        match build_service_trigger(
            &providers,
            &config,
            &config.services[0],
            &ChildProcessGroups::new(),
        ) {
            Err(ConfigError::InvalidSetting {
                kind,
                key,
                line,
                problem,
            }) => {
                assert_eq!(kind, "linear");
                assert_eq!(key, "poll_intervl");
                assert_eq!(line, 7, "the offending line, not the block's");
                assert_eq!(
                    problem,
                    "unknown setting `poll_intervl`; did you mean `poll_interval`?"
                );
            }
            Err(other) => panic!("expected an InvalidSetting, got {other:?}"),
            Ok(_) => panic!("an unknown setting must fault"),
        }
    }

    #[test]
    fn a_missing_required_setting_in_a_plugin_block_faults_at_the_block_line() {
        // An omission points at the block's own opening brace, never the
        // meaningless line 0 — `require_present`'s contract, inherited unchanged.
        let (_tmp, providers) = linear_registry();
        let config = load_src(&linear_config("    api_key \"k\""));
        match build_service_trigger(
            &providers,
            &config,
            &config.services[0],
            &ChildProcessGroups::new(),
        ) {
            Err(ConfigError::InvalidSetting {
                kind, key, line, ..
            }) => {
                assert_eq!((kind.as_str(), key.as_str()), ("linear", "team"));
                assert_eq!(line, 4, "the block line, never a meaningless 0");
            }
            Err(other) => panic!("expected an InvalidSetting, got {other:?}"),
            Ok(_) => panic!("a missing required setting must fault"),
        }
    }

    #[test]
    fn the_manifests_cardinality_reaches_reject_unknown() {
        // Both directions over one fixture: the DECLARED repeatable key may repeat, and a
        // single-valued neighbour may not — so a manifest's `repeatable` list really is
        // what `reject_unknown` is handed, rather than an empty default that would let
        // every repeat through.
        let (_tmp, providers) = linear_registry();
        let build = |body: &str| {
            let config = load_src(&linear_config(body));
            build_service_trigger(
                &providers,
                &config,
                &config.services[0],
                &ChildProcessGroups::new(),
            )
        };
        assert!(
            build("    api_key \"k\"\n    team \"media\"\n    label \"bug\"\n    label \"ops\"")
                .is_ok(),
            "a declared repeatable key may repeat"
        );
        match build("    api_key \"k\"\n    team \"media\"\n    team \"ops\"") {
            Err(ConfigError::InvalidSetting {
                key, line, problem, ..
            }) => {
                assert_eq!(key, "team");
                assert_eq!(line, 7, "the repeat's line — the one to delete");
                assert!(problem.contains("is set more than once"), "{problem}");
            }
            Err(other) => panic!("expected an InvalidSetting, got {other:?}"),
            Ok(_) => panic!("an undeclared repeat must fault"),
        }
    }

    #[test]
    fn the_candidate_set_includes_plugin_kinds() {
        // The did-you-mean candidate set is built-ins PLUS what is installed, so a
        // typo of a plugin kind gets the hint a built-in's typo gets — through the very
        // `nearest_keyword` call the two `UnknownKind` sites make.
        let (_tmp, providers) = linear_registry();
        let triggers = providers.trigger_kinds();
        assert!(triggers.contains(&"linear"), "{triggers:?}");
        assert!(triggers.contains(&INTERVAL_KIND), "built-ins survive");
        assert!(
            triggers.windows(2).all(|pair| pair[0] < pair[1]),
            "sorted: {triggers:?}"
        );
        assert_eq!(
            afkd_config::nearest_keyword("linaer", &triggers),
            Some("linear".to_string())
        );
        let workers = providers.worker_kinds();
        assert_eq!(
            afkd_config::nearest_keyword("linear-bo", &workers),
            Some("linear-bot".to_string())
        );
        // And the built-in registry does not: the candidate set widens only where a
        // manifest was actually loaded.
        assert!(!ProviderRegistry::builtin()
            .trigger_kinds()
            .contains(&"linear"));
    }

    #[test]
    fn a_plugin_kinds_duration_keys_reach_the_schema() {
        // A declared duration key compares by VALUE, so a reload of `2m` written
        // `120s` is a no-op — while an undeclared key of the same block keeps its spelling
        // as its identity. Driven through `behaves_the_same`, the reload's own predicate.
        use afkd_config::SettingsSchema;
        let (_tmp, providers) = linear_registry();
        let schema = providers.schema();
        assert_eq!(schema.trigger_duration_keys("linear"), ["poll_interval"]);
        assert_eq!(schema.worker_duration_keys("linear-bot"), ["think_time"]);
        // The built-in tables still answer for a built-in kind, and an unregistered kind
        // still gets `&[]` — the fall-through, unchanged.
        assert_eq!(
            schema.trigger_duration_keys(INTERVAL_KIND),
            afkd_config::INTERVAL_DURATION_KEYS
        );
        assert!(schema.trigger_duration_keys("nobody").is_empty());

        let minutes = load_src(&linear_config(
            "    api_key \"k\"\n    team \"media\"\n    poll_interval 2m",
        ));
        let seconds = load_src(&linear_config(
            "    api_key \"k\"\n    team \"media\"\n    poll_interval 120s",
        ));
        let other_team = load_src(&linear_config(
            "    api_key \"k\"\n    team \"ops\"\n    poll_interval 2m",
        ));
        assert!(
            reconcile::behaves_the_same(&minutes, &seconds, &schema),
            "a declared duration key compares by value"
        );
        assert!(
            !reconcile::behaves_the_same(&minutes, &other_team, &schema),
            "an undeclared key keeps its spelling as its identity"
        );
        assert!(
            !reconcile::behaves_the_same(&minutes, &seconds, &factories::BuiltinSchema),
            "and without the manifest the two are NOT the same — the schema is doing the work"
        );
    }

    #[test]
    fn a_plugin_trigger_kinds_host_requirements_reach_the_built_graph() {
        // `doctor`'s front half, verbatim (`build_services` + `gather_host_requirements`)
        // with the fixture registry injected. This is the plumbing that did not exist — no
        // built-in trigger declares a requirement — so the negative control matters: the
        // same config through the compiled-in registry does not construct at all.
        let (_tmp, providers) = linear_registry();
        let src = linear_config("    api_key \"k\"\n    team \"media\"");
        let reqs = gather_with(&providers, &src);
        assert!(
            reqs.contains(&HostRequirement::Executable {
                program: "linear-cli".to_string(),
                probe_args: vec!["--version".to_string()],
            }),
            "the manifest's trigger requirement reaches doctor: {reqs:?}"
        );
        // The worker's own requirement is still there beside it — the fold adds, never
        // replaces.
        assert!(reqs.iter().any(|r| matches!(
            r,
            HostRequirement::Executable { program, .. } if program == "claude"
        )));
    }

    #[test]
    fn a_plugin_worker_kinds_host_requirements_reach_the_built_graph() {
        let (_tmp, providers) = linear_registry();
        let reqs = gather_with(
            &providers,
            r#"
            agent bot { worker linear-bot { } }
            service cards {
              trigger interval { }
              run { run_agent bot { prompt "hi" } }
            }
            "#,
        );
        assert!(
            reqs.contains(&HostRequirement::Executable {
                program: "linear-bot".to_string(),
                probe_args: vec!["--version".to_string()],
            }),
            "{reqs:?}"
        );
    }

    #[test]
    fn gather_for_is_gather_with_a_builtin_registry() {
        // The refactor is behaviour-preserving: `gather_for`'s fourteen existing callers are
        // not silently re-scoped by the new parameter. One realistic fixture — a claude
        // agent with a skill, under a sandbox — judged by both helpers.
        let src = r#"
            sandbox tight { network none }
            agent coder { worker claude { skills trello } }
            service cards {
              trigger interval { }
              run { in_sandbox tight { run_agent coder { prompt "hi" } } }
            }
            "#;
        assert_eq!(
            gather_for(src),
            gather_with(&ProviderRegistry::builtin(), src)
        );
    }

    #[test]
    fn a_builtin_registry_never_reads_the_plugins_root() {
        // The seam's guard. A build takes its registry as an argument and reaches no
        // filesystem, so a plugins root planted under the process's own anchor cannot
        // steer it — which is what keeps `ENV_LOCK`'s contents-exemption above earned
        // rather than assumed, for every unlocked build call site in this binary.
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().expect("tempdir");
        let root = config_dir_in(home.path()).join(paths::PLUGINS_SUBDIR_LEAF);
        std::fs::create_dir_all(root.join("linear")).expect("plugins root");
        std::fs::write(
            root.join("linear").join(plugins::MANIFEST_FILENAME),
            plugin_manifest(),
        )
        .expect("manifest");
        let prior = swap_home(Some(&home.path().display().to_string()));

        // The positive control first: discovery through the very anchor just planted DOES
        // see it, so the negative below cannot pass because the fixture is inert.
        let (discovered, faults) = ProviderRegistry::discover_plugins();
        assert!(faults.is_empty(), "{faults:?}");
        assert!(
            discovered.trigger("linear").is_some(),
            "the fixture is live"
        );

        let config = load_src(&linear_config("    api_key \"k\"\n    team \"media\""));
        let built = build_services(
            &ProviderRegistry::builtin(),
            &config,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            None,
            None,
            LogFormat::Console,
        );
        restore_home(prior);
        match built {
            Err(ConfigError::UnknownKind { kind, .. }) => assert_eq!(kind, "linear"),
            Err(other) => panic!("expected an UnknownKind, got {other:?}"),
            Ok(_) => panic!("a `builtin()` build must not see the planted root"),
        }
    }

    #[test]
    fn a_manifest_fault_is_a_finding_against_the_manifest_path() {
        // `installed()` locates each fault at its manifest path —
        // the `Finding` shape the CLI splices ahead of `validate_report`'s own errors — and
        // the plugins that DID load still resolve beside it.
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().expect("tempdir");
        let root = config_dir_in(home.path()).join(paths::PLUGINS_SUBDIR_LEAF);
        for (name, manifest) in [
            ("linear", plugin_manifest().to_string()),
            (
                "zed",
                plugin_manifest()
                    .replace("name = \"linear\"", "name = \"zed\"")
                    .replace("proto = 1", "proto = 4"),
            ),
        ] {
            std::fs::create_dir_all(root.join(name)).expect("plugin dir");
            std::fs::write(root.join(name).join(plugins::MANIFEST_FILENAME), manifest)
                .expect("manifest");
        }
        let prior = swap_home(Some(&home.path().display().to_string()));
        let (providers, findings) = ProviderRegistry::installed();
        let strict = ProviderRegistry::installed_strict();
        restore_home(prior);

        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(
            findings[0].file,
            root.join("zed").join(plugins::MANIFEST_FILENAME)
        );
        assert!(
            matches!(&findings[0].error, ConfigError::PluginManifest { .. }),
            "{:?}",
            findings[0].error
        );
        // A path-located variant: the card renders the bare path, never a `:0`.
        assert_eq!(findings[0].error.line(), None);
        assert!(
            providers.trigger("linear").is_some(),
            "the good plugin still loads beside the broken one"
        );
        // `installed_strict` is the same walk, first-fault: daemon start, `doctor` and the
        // run path refuse where `validate` cards them all.
        match strict {
            Err(ConfigError::PluginManifest { path, problem }) => {
                assert_eq!(path, root.join("zed").join(plugins::MANIFEST_FILENAME));
                assert_eq!(problem, "declares plugin protocol 4; this afkd speaks 1");
            }
            Err(other) => panic!("expected a PluginManifest fault, got {other:?}"),
            Ok(_) => panic!("installed_strict must refuse a broken manifest"),
        }
    }

    #[test]
    fn installed_strict_is_the_first_fault_installed_collects_every_one() {
        // Three broken plugins, one walk, two verdicts — so the two constructors cannot
        // drift into disagreeing about what is wrong, only about how many say so.
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().expect("tempdir");
        let root = config_dir_in(home.path()).join(paths::PLUGINS_SUBDIR_LEAF);
        for name in ["aa", "bb", "cc"] {
            std::fs::create_dir_all(root.join(name)).expect("plugin dir");
            std::fs::write(
                root.join(name).join(plugins::MANIFEST_FILENAME),
                plugin_manifest()
                    .replace("name = \"linear\"", &format!("name = \"{name}\""))
                    .replace("proto = 1", "proto = 3"),
            )
            .expect("manifest");
        }
        let prior = swap_home(Some(&home.path().display().to_string()));
        let (_providers, findings) = ProviderRegistry::installed();
        let strict = ProviderRegistry::installed_strict();
        restore_home(prior);

        assert_eq!(findings.len(), 3, "validate cards every one: {findings:?}");
        assert_eq!(
            findings[0].file,
            root.join("aa").join(plugins::MANIFEST_FILENAME)
        );
        assert_eq!(
            strict.err().map(|e| e.to_string()),
            Some(findings[0].error.to_string()),
            "the strict verdict is the collecting pass's FIRST fault, verbatim"
        );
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
                    role: "trigger".to_string(),
                    suggestion: None,
                    kind: "linear".to_string(),
                    line: 3,
                },
            }],
            warnings: Vec::new(),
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
                    problem: "declares plugin protocol 2; this afkd speaks 1".to_string(),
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
        // And an empty splice leaves the report exactly as it was.
        let before = report.errors.len();
        splice_manifest_faults(&mut report, Vec::new());
        assert_eq!(report.errors.len(), before);
    }
}
