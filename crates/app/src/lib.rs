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
//! types through the [`afkd_lang`] re-export), and the single place that
//! names Claude: it holds the **provider registry** mapping a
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

use std::collections::{BTreeMap, HashMap};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use afkd_engine::active_runs::ActiveRuns;
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::log::stdio_sink;
use afkd_engine::queue::{Lane, QueueRegistry};
use afkd_engine::readiness::HostRequirement;
use afkd_engine::run_ref;
use afkd_engine::sandbox::{SandboxPolicy, SandboxStack};
use afkd_engine::step::Body;
use afkd_engine::supervisor::SupervisedService;
use afkd_engine::trace::TraceHandle;
use afkd_engine::worker::Worker;
use afkd_lang::ir;
use afkd_lang::{
    instance_base, name_segment, Agent, Config, ConfigError, ConfigWarning, Finding, LoadOutcome,
    PoolSpec, Sandbox, Service, SettingsTree, SettingsValue,
};
use afkd_sandbox::Confiner;
use afkd_system::service::ScratchPolicy;
use afkd_system::{
    probe_host, ChildProcessGroups, LinePrefix, ServiceDef, ServiceRunner, SystemClock,
    SystemLogClock,
};

mod bootstrap;
pub use bootstrap::{bootstrap_home, BootstrapError};

mod configload;

mod unpack;
pub use unpack::{unpack_skills, UnpackReport, UnpackSkillsError};

mod fmt;
// The `afkd fmt` command: the canonical printer over files, directories and
// stdin. The CLI only routes and renders the report.
pub use fmt::{format_paths, format_text, FmtFault, FmtFile, FmtOutcome, FmtReport, STDIN_NAME};

mod paths;
pub use paths::{default_config_path, DefaultConfigPathError, Family};
// afkd's directory vocabulary moved to the sibling `paths` module; the staying caller
// (`skill_prep_for`) and `mod tests` keep naming this one by bare name. The three
// per-family resolvers are reached as `paths::config_dir()` etc., so the family a call
// site belongs to is visible where it is used.
use paths::SKILLS_SUBDIR_LEAF;

mod plugins;
// The installed-plugin tier (ADR-0082). Only the registry's discovery constructors, the
// install verbs and `installed_plugins` walk it; every build function takes a
// `&ProviderRegistry` instead, so nothing on a build path ever walks the plugins root.
pub use plugins::{installed_plugins, PluginsReport};

// Realistic proto 2 manifests (ADR-0083) for the tests of discovery, install and the load.
#[cfg(test)]
mod manifest_v2;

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
    install_plugin, uninstall_plugin, update_plugins, InstallProgress, InstallReport, PluginUpdate,
    PluginVerbError, UninstallReport, UpdateOutcome, UpdateReport,
};

mod selfuninstall;
// `afkd self-uninstall`: the survey of what afkd left on this machine and the removal of
// each item of it. Every path, git and systemd rule lives there; the CLI asks and renders.
pub use selfuninstall::{
    remove_item, stop_daemon, survey_self_uninstall, sweep_state_dir, Item, ItemKind, Removal,
    StopRefusal, Survey,
};

mod pluginworker;
// The worker half of the plugin provider protocol (ADR-0082 §5), beside the tier that
// discovers the manifest declaring it. Reached only by `factories`, which constructs it
// for a manifest-declared `worker` kind; nothing here is part of the crate's public API.

mod plugintrigger;
// The trigger half of the same protocol (ADR-0082 §6): the `hello`/`poll`/`finish`
// exchange with one long-lived child, as a `ForgeUnits` half over the vendor-blind
// unit-drive spine. Reached only by `factories`, exactly as the worker half is.

mod pluginaction;
// Plugin actions typed against the manifest (lang-v2 §16.3): the binding half
// of the `call` request. Reached by `plugintrigger` and `plugincall`, its two wires.

mod plugincall;
// A plugin action no trigger child serves, run in a child of its own for that one call
// (lang-v2 §16.3). Reached by the wiring below, which injects it as the engine's
// `PluginCalls` seam, and hands it the providers' settings table it reads at each call.
use plugincall::ProviderSettings;

mod companion;
// The companion half of ADR-0082: the daemon runs one child per installed companion,
// keeps it alive, and ends it on the way down. Reached only by `headless`, which owns the
// lifetime, and by `factories`, which folds the registry and the config into its specs.

mod factories;
// The vendor factory-wiring concern moved to the sibling `factories` module; the
// staying callers (`build_services`, `build_service`) and `mod tests` keep naming
// its items by bare name. Nothing here is part of the crate's public API.
pub use factories::ProviderRegistry;
use factories::{build_worker_router, BuiltTrigger, ServiceCtx, TriggerProvision};

mod reconcile;
// The ADR-0028 reload reconcile model moved to the sibling `reconcile` module; the
// reload path reaches it through `headless`, and the only caller left here is the
// keyless gate (`claim_ref_errors`), which borrows its reachability walk so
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

/// The daemon's run-time lookup a graceful quit orders the services by (ADR-0026's
/// 2026-10-07 amendment): the run corpus and the status model's last run.
mod runtimes;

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

/// The dial the one-shot CLI verbs below share: target, password redial, reader thread.
mod client;

/// The one-shot control client (ADR-0079 §2a): `afkd start|stop|restart|run <service>` and
/// `afkd stop --abandon <service>`, sending one operator verb over the same control wire the dashboard uses.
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
    card_lines, card_rows, checked_files_lines, invalid_verdict, more_errors_line, valid_verdict,
    validate_card, CardLine, CardRow, ValidateCard, MAX_ERRORS_PER_FILE,
};

/// The `afkd @host validate` read (ADR-0079 §2g): the dry run a reload is not — the daemon
/// re-reads the config on **its own** disk and serves the findings card, applying nothing.
/// Remote-only, like `doctor`: a local `validate` never comes through here.
mod validateclient;
pub use validateclient::{query_validate, ValidateAnswer};

/// The one-shot `afkd queue` (ADR-0079 §2e): the seventh operator verb, reading a daemon's
/// queue lanes off its attach snapshot and setting one lane's capacity over the control wire —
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

pub use afkd_engine::worker;
pub use afkd_lang;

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

/// The built-in `webhook` doorbell trigger's kind (ADR-0055): a service that runs when an
/// authenticated inbound request for its secret `id` arrives. Core, not a vendor —
/// registered next to [`INTERVAL_KIND`]. The HTTP *server* lives only in `afkd-system`
/// (over its own accept loop); this name is the engine-native `webhook`.
const WEBHOOK_KIND: &str = "webhook";

/// The built-in `manual` trigger's kind: a service with **no native trigger source** that
/// runs **only** on the operator's `t` key (no schedule, no poll). Core, not a vendor —
/// registered next to [`INTERVAL_KIND`]. Its factory sets `built.manual`, which the
/// run-naming layer reads to stamp the on-demand `-m` signal (ADR-0050 §6a).
const MANUAL_KIND: &str = "manual";

/// Load and validate the configuration rooted at `path` from the filesystem.
///
/// A missing or unreadable main file surfaces as a structured
/// [`ConfigError::ReadMainConfig`] (ADR-0002/0003), not as a generic error.
///
/// The run path's chokepoint (`cli::run_mode → load`): it pairs the shared
/// `configload::strict` body with [`emit_config_warnings`], so any non-fatal
/// [`ConfigWarning`] the load raises is printed to stderr **here** as a plain
/// per-warning line. The other surfaces load through the same body but choose their own
/// presentation: both `validate` and `doctor` **return** their warnings for the CLI to
/// present — `validate` *cards* them, `doctor` prints them as one block ahead of the host
/// section — [`build_reload`] prints them to the daemon's stderr and hands them out for
/// the reload frame, and the client verbs read through [`load_quiet`], which drops them.
/// The warning is non-fatal by construction: it rides only the `Ok` path, then the
/// `Config` is returned unchanged.
///
/// `providers` carries the installed plugins a config language v2 file's imports resolve
/// against (ADR-0083); like every build function, the load never discovers them itself.
pub fn load(path: impl AsRef<Path>, providers: &ProviderRegistry) -> Result<Config, ConfigError> {
    let (config, warnings) = configload::strict(path.as_ref(), providers)?;
    emit_config_warnings(&warnings);
    Ok(config)
}

/// The client verbs' best-effort read for the client defaults — the `top.afkd` beside the
/// entry file, read whether or not a `daemon.afkd` exists (lang-v2 §17.2). `None` when that does not load, so the defaults
/// apply. Warnings are dropped: they belong to the config commands and the run, not to
/// every verb.
pub(crate) fn load_quiet(path: impl AsRef<Path>) -> Option<Config> {
    configload::client(path.as_ref()).config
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

/// Stamp `problem` with the `path:line` of `key` in a wiring-layer block's `settings`,
/// falling back to the block's own `block_line` when the key is absent (`line_of` returns
/// 0 for a missing key), so the stamp always points somewhere real. The one stamp the
/// opaque blocks the wiring layer reads (`bind`, `top`) share.
pub(crate) fn setting_stamp(
    config_path: &Path,
    settings: &SettingsTree,
    block_line: usize,
    key: &str,
    problem: String,
) -> String {
    let line = match settings.line_of(key) {
        0 => block_line,
        line => line,
    };
    format!("{}:{line}: {problem}", config_path.display())
}

/// Load and validate the configuration at `path` through **both** layers — the
/// load-time check ([`afkd_lang::load_v2`]: load → resolve → check → build →
/// lower) and the wire-time construction (`build_services`: the worker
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
    let outcome: LoadOutcome = configload::collecting(path, providers);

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
    let (errors, mut worker_warnings) = collect_wiring_errors(providers, &config, path);
    // The checker already raises each of these in the §18.1 shape, at the file and span
    // that wrote it (an unresolved skill, a monthly day some months lack, an `instances
    // auto` behind a kind that claims nothing); the wiring pass's own row would say it
    // twice, at the root file.
    worker_warnings.retain(|w| {
        !matches!(
            w,
            ConfigWarning::UnbundledSkill { .. }
                | ConfigWarning::MonthlyDayOvershoot { .. }
                | ConfigWarning::MonthlyOrdinalOvershoot { .. }
                | ConfigWarning::AutoInstancesWithoutClaims { .. }
        )
    });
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
    report.errors.splice(0..0, faults);
}

/// Accumulate the **wiring-layer** faults of an otherwise-clean [`Config`]: the
/// shared worker router, each defined sandbox policy, and the **per-service trigger**
/// build (where a trigger `UnknownKind` and a provider `InvalidSetting` — incl. the
/// missing required setting of a plugin kind — surface).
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
    let roster: Arc<[String]> = service_roster(config).into();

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
    // Each defined sandbox policy's load-time well-formedness (ADR-0011 §6).
    if let Err(err) = checked_sandbox_registry(config) {
        errors.push(err);
    }
    // The per-service trigger build — where a provider `InvalidSetting` (e.g. a
    // plugin kind missing a required setting) surfaces. Each service is independent, so
    // one bad trigger does not mask another.
    for service in &config.services {
        // A minimal, never-emitting context: this pass constructs each trigger only to
        // read its faults and warnings, never runs it.
        let ctx = ServiceCtx {
            root: service.root.clone(),
            scratch_root: scratch_root(config, service),
            service_name: service.name.clone(),
            service_roster: Arc::clone(&roster),
            sink: stdio_sink(),
            report: afkd_engine::report::ReportHandle::noop(),
            // A default naming clock and no file-log tee (ADR-0050).
            naming_clock: Arc::new(afkd_engine::logclock::EpochLogClock),
            run_log: None,
            trace_sink: None,
            // Hermetic: a `webhook` trigger here uses a detached source and never binds a
            // socket (ADR-0055) — the same never-run posture as `run_log: None`.
            webhook_bind: false,
            // No lane either: nothing here ever polls, claims or runs, so a claim-bearing
            // trigger has nothing to serialize against.
            queue: None,
            // Built exactly as the run path builds it, so the trigger `validate` constructs
            // is the one a run would; nothing here ever mints a dir under it.
            ephemeral_scratch_root: (!service.persist_runs)
                .then(|| ephemeral_scratch_root(&std::env::temp_dir(), service)),
        };
        match build_trigger(providers, service, &ctx, &process_groups) {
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
                // no unit — a keyless service has no claim. Only run it for a claim-less
                // trigger; under a claim-bearing one the reference is legal here.
                if !built.provides_claim {
                    errors.extend(claim_ref_errors(config, service, &service.trigger.kind));
                }
                // ADR-0047's `auto` amendment: an elastic pool only buys throughput
                // behind a **claim-bearing** trigger, where a second copy takes the next
                // unclaimed unit off a shared queue. `provides_claim` is that
                // declaration — set at each factory site and documented as "this trigger
                // claims a unit" — so the warning reads it rather than carrying a second
                // kind→bool table that could silently disagree with it. Non-fatal: a
                // copy behind a scheduler runs its own schedule, which is well-defined,
                // just not what the operator wanted. Named as authored — `bosse`, not
                // the pool's copy 0 `bosse.0` — since that is the block the operator edits.
                if service.pool == Some(PoolSpec::Auto) && !built.provides_claim {
                    warnings.push(
                        ConfigWarning::AutoInstancesWithoutClaims {
                            service: instance_base(&service.name)
                                .unwrap_or(&service.name)
                                .to_string(),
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
    }

    // Each declared `skills` name neither the compiled-in embed nor an installed plugin
    // carries (ADR-0017 §5, ADR-0082 amendment) — a note, not a fault: only `doctor` may
    // stat the physical roots that could still supply it. Stamped with the root config
    // `path` like the warnings above (the collector, being hermetic, knows no path).
    // Hermetic itself: it reads the lowered config, the compiled-in embed, and the plugin
    // inventory the carried registry already holds — never the filesystem.
    warnings.extend(
        collect_unbundled_skill_warnings(config, &providers.plugins.skill_names())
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

/// Build one service's trigger provider over `ctx` — the fault-bearing per-service wiring
/// step `validate`'s accumulating pass and the run path's [`build_service`] share, so the
/// two cannot drift: look the kind up (an unknown one is [`ConfigError::UnknownKind`]) and
/// construct it from its settings (a bad setting is [`ConfigError::InvalidSetting`]),
/// **returning the whole [`BuiltTrigger`]** — its non-fatal [`ConfigWarning`]s (today a
/// `monthly` overshoot, ADR-0048) with an empty `file` for the caller to stamp, plus its
/// `provides_claim` capability flag the keyless-gate check reads.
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
            role: "trigger".to_string(),
            suggestion: afkd_lang::nearest_keyword(kind, &providers.trigger_kinds())
                .map(str::to_owned),
            kind: kind.clone(),
            line: service.trigger.line,
        })?;
    match provision {
        TriggerProvision::Builtin(factory) => {
            factory(&service.trigger.settings, ctx, process_groups)
        }
        // A plugin-provided kind validates its block against the manifest and constructs
        // its trigger without spawning anything (ADR-0082 §6): the child is started at the
        // first poll of an arming, so `doctor` — which builds through this same path —
        // stays hermetic, and a plugin that cannot run is the *drive*-time fault rather
        // than a config error.
        TriggerProvision::Plugin(decl) => factories::plugin_trigger_factory(
            decl,
            &service.trigger.settings,
            &service_hooks(service),
            ctx,
            process_groups,
        ),
    }
}

/// The keyless-gate join (ADR-0067): every `@{run:thread}` reference in a worker
/// setting of an agent `service` can actually run, when `service`'s trigger claims no
/// unit (`kind` is one of the seven keyless kinds). Such a reference names a claimed
/// unit that a keyless service does not have, so it is a hard `path:line` fault — one
/// per offending atom.
///
/// The reachable agents come from the same walk [`crate::reconcile::effective_def`]
/// makes over `[init, on_trigger, cleanup]`, v2 slots and hooks included, and the procs
/// they reach; the reference is detected beside the
/// `@{run:…}` grammar via [`run_ref::mentions_pre_run`], never a raw string scan. The
/// const pass leaves
/// `@{run:…}` literal, so the reference survives verbatim into `agent.settings`.
fn claim_ref_errors(config: &Config, service: &Service, kind: &str) -> Vec<ConfigError> {
    let mut refs = ReachableRefs::default();
    let mut seen_workflows: Vec<&str> = Vec::new();
    for body in service.bodies() {
        collect_reachable_refs(body, config, &mut refs, &mut seen_workflows);
    }
    let mut errors = Vec::new();
    for name in &refs.agents {
        let Some(agent) = config.agents.iter().find(|a| &a.name == name) else {
            continue;
        };
        collect_claim_refs(&agent.settings, agent, kind, &mut errors);
    }
    errors
}

/// Walk `settings` (recursing into any nested block, defensively — worker settings are
/// flat today) for a `@{run:thread}` reference in any scalar or list atom, pushing one
/// [`ConfigError::InvalidSetting`] per offender. `kind` is the claim-less trigger kind,
/// folded into the message; the error's own `kind` is the **worker** kind (this is an
/// invalid worker setting).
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
            None => &[],
        };
        if atoms.iter().any(|a| run_ref::mentions_pre_run(a)) {
            errors.push(ConfigError::InvalidSetting {
                kind: agent.worker_kind.clone(),
                key: entry.key.clone(),
                line: entry.line,
                problem: format!(
                    "a `per_claim` session keys the conversation by the claimed unit, \
                     but the `{kind}` trigger claims none — drop `session per_claim`, or \
                     use the agent only under a claiming trigger"
                ),
            });
        }
        if let Some(block) = &entry.block {
            collect_claim_refs(block, agent, kind, errors);
        }
    }
}

/// The shared front-half both [`validate`] and [`doctor`] drive: load the config
/// (via `configload::strict`, **without** emitting warnings) and construct it through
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
    let (config, warnings) = configload::strict(path.as_ref(), providers)?;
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
        // And a throwaway settings table, for the same reason: no call is ever made.
        &ProviderSettings::new(BTreeMap::new()),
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
/// **built-in** trigger (interval, webhook) contributes nothing — its only dependency is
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
    /// The kind of trigger that runs the service (`interval` / `webhook` / …),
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
        /// handed BOTH to every built service (which registers its runs into it) AND to
        /// the Supervisor (which reads it), so the write and read sides are the same Arc.
        /// A cold reload builds a reload-added service against this **same** retained Arc.
        active_runs: Arc<ActiveRuns>,
        /// The shared queue registry (`queue NAME`) every built service resolves its
        /// lane out of. Minted here — the single production mint point, exactly as
        /// `active_runs` is — and returned so a **cold reload** builds against the same
        /// one: a second registry would mint a second `heavy`, and the two generations
        /// would run concurrently on what the operator wrote as one lane.
        queues: Arc<QueueRegistry>,
        /// The shared table of the providers' settings files every built service's
        /// per-call children are sent (lang-v2 §16.4). Minted here, as `queues` is, and
        /// returned so every cold reload builds against the same one, and an applied
        /// reload swaps what it holds.
        provider_settings: Arc<ProviderSettings>,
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
    // And the providers' settings table: one for the process, which a reload swaps.
    let provider_settings = ProviderSettings::new(factories::provider_settings(providers, config));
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
    // Write each declared lane's capacity, at the **apply** point rather than inside
    // `build_services`: a build may be for a reload that is later refused, and moving a
    // live lane for one would be a half-applied config. The registry above is minted in
    // this very function, so the hermetic `validate`/`doctor` build sharing this path
    // writes a throwaway.
    queues.apply_capacity(&config.queues);
    Ok(FirstBuild::Ready {
        process_groups,
        active_runs,
        queues,
        provider_settings,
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
        /// The loaded config's non-fatal warnings, already printed to the daemon's own
        /// stderr and handed out here for the reload frame, so the client that asked
        /// reports the daemon's file rather than its own.
        warnings: Vec<ConfigWarning>,
    },
    /// The reload cannot be honored — an unhonorable sandbox on this host, or a reload
    /// that newly needs confinement the running chokepoint lacks (ADR-0011 §6/§7). The
    /// message is surfaced as a footer flash; nothing running is touched (keep-last-good).
    Refused(String),
}

/// The reload-time message when a reload **newly requires** sandbox confinement that
/// the running chokepoint was not started with (ADR-0028, Feedback #1).
const RELOAD_NEEDS_CONFINER: &str =
    "this reload now requires sandbox confinement, but afkd was started without a \
     confiner installed; restart afkd to adopt it (a confiner cannot be hot-swapped \
     onto a running supervisor - keeping the previous configuration)";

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
/// a reload-added/replaced service must register its runs into the **same** long-lived
/// registry the Supervisor's Force arm reads, or a force-stop of that service would find
/// no token and fail to kill its child — so the retained `active_runs` Arc threads through
/// here too, exactly as `process_groups` does — and so does the retained `queues`
/// registry, or a cold reload would mint a second lane per name and let a reloaded
/// service run alongside the very service it declared it must never overlap. The retained
/// `provider_settings` table is threaded the same way; the reload's own settings are written
/// into it only once the reload is applied, never here.
///
/// **The confiner-presence guard (Feedback #1):** the chokepoint's confiner is baked in
/// at construction. `select_confiner` on the new config is reconciled against
/// [`ChildProcessGroups::has_confiner`]:
/// - `Refused(why)` → [`ReloadBuild::Refused`] (an unhonorable sandbox on this host).
/// - `Confiner(_)` but the chokepoint has **no** confiner installed → refuse at reload
///   time (a confiner cannot be hot-swapped, [`RELOAD_NEEDS_CONFINER`]).
/// - `Unconfined`, or `Confiner(_)` with a confiner installed → honorable; build.
///
/// The freshly-selected confiner is inspected for presence only and dropped — every
/// spawn still goes through the retained chokepoint (confiner-*kind* hot-swap is out of
/// scope for Phase 1).
///
/// The load's non-fatal warnings print to the daemon's own stderr (daemon.log) on every
/// arm, as the run path's [`load`] does, and ride [`ReloadBuild::Ready`] out to the
/// reload frame.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_reload(
    providers: &ProviderRegistry,
    path: impl AsRef<Path>,
    process_groups: &Arc<ChildProcessGroups>,
    active_runs: &Arc<ActiveRuns>,
    queues: &Arc<QueueRegistry>,
    provider_settings: &Arc<ProviderSettings>,
    sink_for: Option<SinkFor>,
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
    format: LogFormat,
) -> Result<ReloadBuild, ConfigError> {
    let (config, warnings) = configload::strict(path.as_ref(), providers)?;
    emit_config_warnings(&warnings);
    match select_confiner(&config) {
        // An unhonorable sandbox on this host: refuse, keep last-good.
        ConfinerSelection::Refused(why) => Ok(ReloadBuild::Refused(why.message())),
        // The reload now needs a confiner the running chokepoint was not started with:
        // refuse at reload time rather than half-apply (Feedback #1).
        ConfinerSelection::Confiner(_) if !process_groups.has_confiner() => {
            Ok(ReloadBuild::Refused(RELOAD_NEEDS_CONFINER.to_string()))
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
                provider_settings,
                sink_for,
                reporter,
                format,
            )?;
            Ok(ReloadBuild::Ready {
                config: Box::new(config),
                services,
                warnings,
            })
        }
    }
}

// --- The provider registry: the one vendor-aware composition point ----------

/// The agent shells the providers validate and the interpreter runs against: every
/// defined agent, its `worker_kind` defaulted.
///
/// An empty `worker_kind` becomes [`DEFAULT_WORKER_KIND`] here, so the router routes
/// by a concrete kind and the core stores no vendor default.
fn resolved_agents(config: &Config) -> Vec<Agent> {
    let mut agents = config.agents.clone();
    for agent in &mut agents {
        if agent.worker_kind.is_empty() {
            agent.worker_kind = DEFAULT_WORKER_KIND.to_string();
        }
    }
    agents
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
/// The source is each `agent` definition's own `skills`, located at the agent's header
/// line.
fn collect_unbundled_skill_warnings(
    config: &Config,
    plugin_skills: &[String],
) -> Vec<ConfigWarning> {
    let mut warnings: Vec<ConfigWarning> = Vec::new();
    for agent in &config.agents {
        for skill in &agent.skills {
            if is_bundled_skill(skill) || plugin_skills.iter().any(|name| name == skill) {
                continue;
            }
            let warning = ConfigWarning::UnbundledSkill {
                agent: agent.name.clone(),
                skill: skill.clone(),
                line: agent.line,
                file: PathBuf::new(),
            };
            // The same name written twice in one definition is one note: dedupe by the
            // whole warning, so nothing that differs in agent or line is collapsed.
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    }
    warnings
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
    provider_settings: &Arc<ProviderSettings>,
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
        provider_settings,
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
/// roster a tracker plugin's park-owner gate tests a marker against, and the `[name]` console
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
    provider_settings: &Arc<ProviderSettings>,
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

    // The name→policy registry, validated and built ONCE here and threaded into every
    // `build_service` — so the per-service walk resolves `in_sandbox` names against this
    // shared registry instead of rebuilding it per service (O(services × sandboxes) →
    // built once).
    let registry = checked_sandbox_registry(config)?;

    let name_width = name_width(config);

    // The real filesystem the per-service build reads skill manifests through
    // (ADR-0044): constructed once and shared, mirroring how the engine's resolution
    // takes a `&dyn FileSystem`. Read-only at build time — no staging, no mutation —
    // so the ADR-0010 hermeticity contract holds.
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
    /// registers its runs into (ADR-0026), so the supervisor's Force arm can resolve
    /// and SIGKILL a wedged service's in-flight child group. The **same** `Arc` the
    /// Supervisor reads (minted by `build_first`); a throwaway on the hermetic
    /// `validate`/`doctor` build, where no run executes so registration is inert.
    active_runs: &'a Arc<ActiveRuns>,
    /// The shared `queue NAME` registry each built service resolves its lane out of
    /// (the **same** `Arc` across boot and every cold reload, minted by `build_first`).
    /// Keyed on the resolved canonical name `validate` stamped onto the service, so a
    /// bare cross-namespace reference and its qualified spelling get the same slot. A
    /// throwaway on the hermetic `validate`/`doctor` build, where nothing runs.
    queues: &'a Arc<QueueRegistry>,
    /// The providers' settings files, which each built service's per-call children are
    /// sent (lang-v2 §16.4): the **same** `Arc` across boot, every cold reload and every
    /// `instances auto` mint, minted by `build_first`. A throwaway on the hermetic
    /// `validate`/`doctor` build, where no call is made.
    provider_settings: &'a Arc<ProviderSettings>,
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
    /// The daemon's [`service_roster`], computed once for the whole build.
    roster: Arc<[String]>,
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

/// Where a run's **verbatim** child output goes — the `run_agent` decoded stream and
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
        provider_settings,
        fs,
        name_width,
        roster,
        sink_for,
        reporter,
        format,
        stamp_clock,
    } = shared;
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
                    stdio_sink(),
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
    // `validate`/`doctor` build never runs, so it just reuses the base `sink`.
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
    // with each run's `trace.jsonl` target by the runner's `PerRunSubdir` path (beside
    // the `run.log` install), so a run that writes a `run.log` writes a `trace.jsonl`.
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
        None => (None, TraceHandle::noop()),
    };

    // The per-service report handle (ADR-0024), bound to the SAME observer Arc and
    // service name the supervisor binds for run events — so a trigger's own non-run
    // diagnostics land on the right card without double-counting runs. The no-op handle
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
        service_roster: Arc::clone(roster),
        sink: Arc::clone(&sink),
        report,
        // The naming clock + file-log tee the vendor `CallerPrepared` triggers mint
        // their per-run dir names and open their `run.log` with (ADR-0050): the same
        // shared clock the sink stamps with, and the run path's tee (`Some` on any
        // supervised run; `None` only on the `validate`/`doctor` build).
        naming_clock: Arc::clone(stamp_clock),
        run_log: run_log.clone(),
        // The per-run trace sink the vendor `CallerPrepared` triggers arm each run's
        // `trace.jsonl` on (ADR-0068). The SAME `Arc<JsonlTraceSink>` the service's
        // `TraceHandle` fans events to (minted just above) and the same one moved into the
        // keyless runner's `.with_trace_sink` below: only one seam runs per service, so
        // whichever path runs arms/clears the one shared sink. `None` on the
        // `validate`/`doctor` build.
        trace_sink: trace_sink.clone(),
        // A `webhook` trigger binds its shared server only on an actual run
        // (ADR-0055/0059). `running` (`reporter.is_some()`) is
        // that signal; the hermetic `validate`/`doctor` build reaches here with no
        // reporter and must not bind. (Previously keyed off `interactive`, which wrongly
        // left a headless webhook trigger unbound.)
        webhook_bind: running,
        // The lane resolved just above, for the claim-bearing triggers that must hold it
        // across their poll and claim rather than only across the run beneath them.
        queue: queue.clone(),
        // A `persist_runs false` plugin trigger's live scratch base: the same temp base
        // the keyless runner below gets through `.with_ephemeral_scratch_root`, so both
        // paths put a live run at `<temp>/afkd/runs/<service>/<run-id>/`.
        ephemeral_scratch_root: (!service.persist_runs)
            .then(|| ephemeral_scratch_root(&std::env::temp_dir(), service)),
    };
    // The run path ignores `built.warnings` (a `monthly` overshoot, ADR-0048): the
    // overshoot is surfaced up-front by `validate_report`, so re-emitting it on run/
    // doctor would double-print — the same documented drop `build_services` applies to
    // the worker warnings.
    let built = build_trigger(providers, service, &ctx, process_groups)?;

    // The named confinement policies the engine resolves `in_sandbox NAME` scopes
    // against (ADR-0015 §2) — the shared, prebuilt registry (one construction for
    // the whole config, threaded in by `build_services`): key-blind (each pairs a
    // name with its opaque policy tree). The runner hands it to the interpreter,
    // which pushes a named policy onto the run's confinement stack for an
    // `in_sandbox` body's dynamic extent. There is no per-service seed (ADR-0015 §3).

    // A config with no sandbox scope declares no confinement requirement (no probe); a
    // config that uses one declares a sandbox readiness probe — without naming any
    // construct by kind. `doctor` walks the built graph reading this field; the
    // supervisor ignores it.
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

    // The per-run captured-output payload for a `run_agent` worker (ADR-0027): the
    // **child-output** sink (`child_sink`, the verbatim branch) plus the service's
    // rendered prefix bytes, so an agent's decoded turn-by-turn output streams into the
    // very ring the `run_cmd` drains use, byte-aligned. Built **unconditionally** (both
    // branches, like `narration` below): the supervised run streams it to `run.log` (and,
    // by hand, the terminal) and out to attached clients — so a headless `run_agent`
    // narrates its progress live instead
    // of sitting silent from `[RUN]` to `[OK]` (ADR-0058), but under a daemon the
    // firehose stays off the journal (ADR-0059). The hermetic `validate`/`doctor` build
    // constructs and drops it without ever running, so the unconditional `Some` is inert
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

    // The service's "program" (body + the registries its code resolves names
    // against), grouped so the always-together values travel as one. The `env`
    // baseline rides along (ADR-0023).
    let def = ServiceDef {
        on_trigger: wrap_service_sandbox(&service.sandbox, &service.on_trigger),
        workflows: config.workflows.clone(),
        agents: agents.to_vec(),
        env: service.env.clone(),
    };

    let scratch = if built.prepares_scratch {
        ScratchPolicy::CallerPrepared
    } else {
        // The keyless path (interval/daily/hourly/watch/monthly and the `manual` `t`): the
        // on-demand signal (ADR-0050 §6a) rides `built.manual` set by the `manual` factory,
        // so the naming layer emits `-m` for an on-demand run and nothing for the others.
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
    // Inject the skill-preparation config (ADR-0017 §4/§8 Revision §2): the search
    // roots + the providers' `kind → staging-subdir` declarations, the same way the
    // sandbox registry is injected. A config that names no skills is unaffected
    // (resolution finds nothing, stages nothing). Reuses the `skill_prep` built above
    // for the ADR-0044 executable collection — one construction, two consumers.
    .with_skill_prep(skill_prep)
    // Hand `daemon.reset_capacity` the same lane registry the boot and every accepted
    // reload apply the declared capacities to, so a reload's new capacity is the one a reset
    // restores.
    .with_queues(Arc::clone(queues))
    // Inject the seam a plugin action no trigger child serves runs through (lang-v2
    // §16.3), beside the skill config and for the same reason: the plugins root is the
    // wiring's knowledge, not the engine's. It spawns nothing until such a call actually
    // runs.
    .with_plugin_calls(Arc::new(plugincall::PluginCallAdapter::new(
        providers,
        Arc::clone(provider_settings),
        Arc::clone(process_groups),
    )))
    // Honour the service's `persist_runs` opt-out (default `true`): with `false`, a
    // successful keyless run deletes its own run dir at teardown, keeping a faulted one.
    // A run-time-teardown concern that lives only on the runner (unrelated to the
    // `SupervisedService.autostart` boot flag).
    .with_persist_runs(service.persist_runs)
    // …and, for that same opt-out, move its LIVE scratch off the persistent tree
    // entirely: an opted-out keyless service mints each run under the OS temp dir, so
    // `<state dir>/runs/<service>/` is never created for it (a faulted run is relocated
    // back onto the persistent tree by the runner's teardown). Only the keyless path — a
    // `CallerPrepared` plugin trigger mints its own per-attempt dir, and the trigger does
    // both itself, through the same functions (`ServiceCtx::ephemeral_scratch_root`,
    // `afkd_system::fs::dispose_run_dir`).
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
        // Stamp the per-run captured-output payload so a `run_agent` worker streams
        // its decoded output into the same console stream as `run_cmd` (ADR-0027/0058),
        // so a headless agent run is not silent. The streamed lines share the same
        // timestamp-prefixed sink (only the inner `StdioSink` bytes are unchanged).
        .with_worker_capture(captured_output)
        // Stamp the per-service narration channel (the service-log overhaul), shared
        // with the worktree adapter, so the interpreter's tagged step start/result
        // lines and the real git-command lines ride the one stamped sink.
        .with_narration(Some(narration))
        // Qualify the two repo-global worktree namespaces (branch + dir) with this
        // service's name so two services sharing a `work_dir` and running the same
        // second — thus minting the SAME run token (Interval/Manual are not service-
        // qualified) — can never reset or remove each other's live checkout. This is
        // the single per-service builder used by both boot and reload, so one line
        // covers every worktree-minting path (mirrors the per-service scratch root).
        .with_worktree_namespace(&service.name)
        // The keyless run-id clock + file-log tee (ADR-0050): the same shared clock
        // the sink stamps with (so a run's dir name and its log stamps read one
        // instant), and the run path's tee the `PerRunSubdir` arm installs each run's
        // `run.log` into (`None` only on the `validate`/`doctor` build).
        .with_naming_clock(Arc::clone(stamp_clock))
        .with_run_log(run_log)
        // Arm the run-trace seam under the same gate as `run.log` (ADR-0068): the keyless
        // `PerRunSubdir` path opens each run's `trace.jsonl` on this sink beside the
        // `run.log`, lazily on the first node; `None` on the `validate`/`doctor` build.
        .with_trace_sink(trace_sink)
        // Register every run's run token in the shared registry the supervisor's Force
        // arm reads (ADR-0026), so a force-stop can SIGKILL a wedged service's in-flight
        // child group. The **same** `Arc` the Supervisor is handed (via `build_first`);
        // inert on the `validate`/`doctor` build (a throwaway registry, no run executes).
        .with_active_runs(Arc::clone(active_runs));

    Ok(SupervisedService {
        name: service.name.clone(),
        // ADR-0043: carry the validated boot-arming flag onto the recipe. Read only at
        // boot (`arm_all`); the reload recipe carries it too but it is not consulted on
        // reload.
        autostart: service.autostart,
        // The per-service run-fault policy: carried onto the recipe so the retained
        // `ReportingRunner` stops the service on its first faulted run. Unlike
        // `autostart` it outlives boot — a re-armed service still carries it.
        stop_on_error: service.stop_on_error,
        // `keep_runs always` keeps every run's record, which a graceful quit reads its
        // typical run time from; `on_fail` keeps only failures, so the quit reads that
        // service's last run in memory instead (ADR-0026's 2026-10-07 amendment).
        keeps_runs: service.persist_runs,
        trigger: built.trigger,
        runner: Arc::new(runner),
        clock: Arc::new(SystemClock),
        init: wrap_service_sandbox(&service.sandbox, &service.init),
        cleanup: wrap_service_sandbox(&service.sandbox, &service.cleanup),
        lifecycle_base,
        host_requirements,
        sink,
        // The per-service run-trace handle (ADR-0068): a real handle over the
        // `JsonlTraceSink` on any supervised run (so a run's node tree is written to
        // `trace.jsonl`), or the zero-cost no-op handle on the `validate`/`doctor` build
        // (`run_log`/`trace_sink` are `None`). The supervisor's `ReportingRunner::stamp`
        // puts this onto every run/lifecycle context.
        trace,
        // The service's mutual-exclusion lane (resolved above the ctx, so the trigger
        // factories get the same `Arc`): every **run** is gated on it, while
        // `init`/`cleanup` pass through un-gated. For a claim-bearing trigger the lane is
        // already in hand by then, and the acquire beneath is the re-entrant no-op.
        queue,
    })
}

/// Desugar the service-level `sandbox NAME` property (ADR-0015 §2) for one lifecycle
/// slot: `None` ⇒ the slot's code unconfined (byte-for-byte today's service);
/// `Some(name)` ⇒ the code confined to `name` as its **outermost** scope, unless the slot
/// has no code, in which case there is nothing to confine and it stays empty
/// ([`Body::confined`]). This is the one place the property becomes runtime confinement —
/// at construction — so nothing downstream learns a new concept: `init`, `run`,
/// `cleanup` and every hook each pass through here identically, and the confinement
/// composes via the meet with any inner `with sandbox(s)` (the property is the outermost
/// scope, so nesting still only narrows — never widens).
fn wrap_service_sandbox(sandbox: &Option<String>, code: &Option<Arc<ir::Code>>) -> Body {
    Body::new(code.clone()).confined(sandbox.as_deref())
}

/// `service`'s trigger hooks (lang-v2 §13.8), each named by its slot and confined by the
/// service's `sandbox` exactly as `init` and `cleanup` are.
fn service_hooks(service: &Service) -> Vec<(String, Body)> {
    service
        .hooks
        .iter()
        .map(|hook| {
            let body = wrap_service_sandbox(&service.sandbox, &hook.body);
            (hook.name.clone(), body)
        })
        .collect()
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
/// colliding on an identical run id (§6b). The segment is the service's identity as
/// [`afkd_lang::name_segment`] folds it.
///
/// A `persist_runs false` service mints its **live** scratch under
/// [`ephemeral_scratch_root`] instead, and this stays the destination its *faulted* (or,
/// on a plugin trigger, *parked*) runs are relocated onto — the persistent place a human
/// looks for a failure.
fn scratch_root(config: &Config, service: &Service) -> std::path::PathBuf {
    runs_base(config, paths::state_dir().as_deref(), &service.root)
        .join(name_segment(&service.name))
}

/// Every service this daemon runs, as a claim-bearing trigger needs to see them: the
/// **fully-qualified** names with their instance suffixes stripped
/// ([`afkd_lang::instance_base`], the repo's one read-side naming rule), de-duplicated
/// and in config order — so a pool's base and its copies collapse to the one service they
/// are (ADR-0047 decision #8).
///
/// The roster answers exactly one question, for exactly one caller: a tracker plugin's
/// park owner marker naming a service *absent* from it is orphaned — renamed, deleted, or
/// moved to another config — and its card falls free to whoever can take it, rather than being
/// stranded forever waiting on a service that will never poll again.
fn service_roster(config: &Config) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    config
        .services
        .iter()
        .map(|service| instance_base(&service.name).unwrap_or(&service.name))
        .filter(|base| seen.insert(*base))
        .map(str::to_string)
        .collect()
}

/// The **ephemeral** per-service scratch base a `persist_runs false` service's runs — a
/// keyless run and a plugin trigger's attempt alike — are minted under:
/// `<temp>/afkd/runs/<service>` — the pre-ADR-0050 anchor, so an opted-out service's live
/// scratch rides the temp dir's tmpfs and `<state dir>/runs/` is never created for it at
/// all. `temp` is a parameter, not an `env::temp_dir()` read
/// (the same pure-seam convention `runs_base` and `tracefile` follow — the env read lives
/// in the one caller), so this is deterministically testable.
///
/// A `runs_dir` directive does **not** enter here: it repoints the *persistent* base, and
/// an opted-out service's live scratch is not persistent. `runs_dir` still governs where
/// a kept opted-out run is relocated to, via [`scratch_root`]. The service segment is
/// [`afkd_lang::name_segment`]'s encoding, as on the persistent side.
fn ephemeral_scratch_root(temp: &Path, service: &Service) -> std::path::PathBuf {
    ephemeral_runs_base(temp).join(name_segment(&service.name))
}

/// The shared parent of every [`ephemeral_scratch_root`], `<temp>/afkd/runs`: the one
/// spelling `self-uninstall` reads to find this home's temp trees by service name.
pub(crate) fn ephemeral_runs_base(temp: &Path) -> std::path::PathBuf {
    temp.join(TEMP_RUNS_SUBDIR)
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
/// `@examples/web_ui/board-tour` for a scoped plugin. It sits **below** the two roots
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
        .with_plugin_roots(providers.plugins.skill_roots())
        .with_bundled(bootstrap::embedded_skills())
}

/// The [`sandbox_registry`] for `config`, after the load-time well-formedness check of
/// every defined sandbox policy (ADR-0011 §6), run HERMETICALLY (ADR-0010):
/// `afkd_sandbox::validate` checks each policy's intent keys offline — no spawn, no
/// probe — so a malformed policy (unknown key incl. the removed `enforcement`, bad
/// `network`, non-string path) fails HERE with a source line, not at first spawn.
/// ADR-0015: a policy is no longer attached per-service, so every *defined* sandbox is
/// validated up front (whether or not an `in_sandbox` step uses it), as one stack of
/// attachments. The one check both `validate`'s accumulating pass and the run path's
/// build take.
fn checked_sandbox_registry(config: &Config) -> Result<Vec<(String, SandboxPolicy)>, ConfigError> {
    let registry = sandbox_registry(&config.sandboxes);
    let all_stack = SandboxStack(registry.iter().map(|(_, p)| p.clone()).collect());
    afkd_sandbox::validate(&all_stack).map_err(|err| ConfigError::InvalidSetting {
        kind: "sandbox".to_string(),
        key: "sandbox".to_string(),
        line: err.line(),
        problem: err.message().to_string(),
    })?;
    Ok(registry)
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

/// The distinct confinement [`SandboxStack`]s a `service` **actually applies** via its
/// own `sandbox` or `with sandbox(…)` scopes in its reachable code (ADR-0015 §2), each
/// as a single-element stack the platform backend must be able to confine on this host
/// (ADR-0014 §7). This is the doctor-only readiness gathering: it walks the
/// constructed graph — the service's `init`/`on_trigger`/`cleanup` and hooks, plus every
/// proc they reach — with the drift walk
/// [`collect_reachable_refs`], resolves each named policy through `registry`, and
/// yields one stack per distinct policy used.
///
/// The walk reads **every** sandbox a body or reached proc names, not only a literal
/// `with sandbox(NAME)`: `sandbox(…)` takes a value, so a
/// proc that confines with its parameter is handed the sandbox at a call site, and
/// confinement selection fails *open* on an under-report (ADR-0011 §5).
///
/// A service with no sandbox anywhere yields **nothing** (no probe); one that
/// uses a sandbox yields a sandbox readiness probe. No construct is named by
/// kind: the walk dispatches on IR shape, exactly as the reload's reachability walk does.
/// Each named policy resolves through the *opaque* registry — no
/// intent key is read here (that is the `afkd-sandbox` algebra's job, ADR-0011
/// §6); the system-side probe asks the backend for a dry-run.
///
/// Each yielded stack is paired with the sandbox name that selected it, so the
/// policy name rides the `Confinable` requirement through to `doctor` (which names
/// each sandbox check by its policy). Callers that only need a yes/no
/// ([`uses_in_sandbox`]) just test emptiness.
pub(crate) fn confinable_stacks(
    config: &Config,
    service: &Service,
    registry: &[(String, SandboxPolicy)],
) -> Vec<(String, SandboxStack)> {
    let mut names: Vec<String> = Vec::new();
    let mut refs = ReachableRefs::default();
    let mut seen_workflows: Vec<&str> = Vec::new();
    // The whole-service `sandbox NAME` property is the outermost scope around every
    // slot (ADR-0015 §2). A service confined *only* via the property still applies that
    // policy, so `doctor` must probe it too — fold the name in as if a top-level
    // `with sandbox(s)` referenced it.
    if let Some(name) = &service.sandbox {
        names.push(name.clone());
    }
    for body in service.bodies() {
        collect_reachable_refs(body, config, &mut refs, &mut seen_workflows);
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

/// Whether a `service` **applies** any sandbox — i.e. it names its own `sandbox`, or its
/// reachable code names one, referencing a defined policy (ADR-0015 §2). The run-time
/// confiner selection (fail-closed) and the doctor gathering share this one
/// key-blind reachability fact, so a service is "sandboxed" by the same definition
/// in both. `registry`-resolved names are filtered, so a sandbox reference to an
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
/// double-run every trigger and race the same forge claim, and the per-home status
/// snapshot + claim journal (ADR-0059) assume a single writer.
#[derive(Debug)]
pub struct InstanceLock {
    _file: std::fs::File,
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
            Ok(InstanceLock { _file: file })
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
pub(crate) fn read_lock_pid(lock_path: &Path) -> Option<u32> {
    std::fs::read_to_string(lock_path).ok()?.trim().parse().ok()
}

/// The status-snapshot path, `~/.local/state/afkd/status.json` (ADR-0059/0075).
pub fn status_file_path() -> Result<PathBuf, DefaultConfigPathError> {
    state_path(paths::STATUS_FILENAME)
}

/// The control-socket path, `~/.local/state/afkd/sock` (ADR-0060 §4, amended by
/// ADR-0075). `pub` so the `afkd top` client card can resolve the same default local
/// endpoint the daemon binds.
pub fn socket_path() -> Result<PathBuf, DefaultConfigPathError> {
    state_path(paths::SOCKET_FILENAME)
}

/// The state file `leaf` under afkd's state directory (ADR-0059/0075) — the status
/// snapshot, the socket, the claim and due journals, the codex session map — or the
/// structured `HomeUnset` fault naming the state family.
pub(crate) fn state_path(leaf: &str) -> Result<PathBuf, DefaultConfigPathError> {
    paths::state_dir()
        .map(|state| state.join(leaf))
        .ok_or(DefaultConfigPathError::HomeUnset {
            family: paths::Family::State,
        })
}

// The surface-parity guardrails (see the module docs): peek↔tree label parity and
// backfill↔live tree parity over one shared adversarial fixture. A sibling test module
// because it is the specification of a cross-surface invariant, not of this file.
#[cfg(test)]
mod parity;

// Loading a config from text in a unit test: v2 through a temp dir, and the one named
// way left to load v1 text.
#[cfg(test)]
mod testconfig;

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_lang::QueuePriority;

    use crate::testconfig::{load_src, load_tree, write_tree};

    // The bootstrap concern moved to the sibling `bootstrap` module (ADR-0020 §3/§4);
    // its `pub(crate)` seeding entry points are reached by path here. `bootstrap_home`
    // / `BootstrapError` ride the crate-root re-export via `use super::*`.
    use crate::bootstrap::{bootstrap_into, bundled_skills, CONFIG_TEMPLATE};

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
    /// `every_shipped_example_config_is_a_tested_contract` asserts the `daemon.afkd`
    /// files on disk and this table name the same set, so a newly shipped example that
    /// is not listed here fails the build. The kinds are the lowered model's.
    struct ExpectedConfig {
        /// The entry file, relative to the `examples/` root (e.g.
        /// `"gallery/02-interval-job/daemon.afkd"`).
        entry: &'static str,
        /// The trigger kind of each service the tree loads, in load order.
        kinds: &'static [&'static str],
    }

    /// Every config tree shipped under `examples/`, with the services it must load.
    /// This is the single source of truth for *what we ship and expect*; the
    /// directory walk in the test is checked against it, so an added or removed
    /// example is caught. Which *files* each tree reads is the binary's to prove:
    /// `crates/cli/tests/e2e_validate.rs` holds every `.afkd` under `examples/` to a
    /// clean `afkd validate` that reached it.
    const SHIPPED_EXAMPLES: &[ExpectedConfig] = &[
        ExpectedConfig {
            // The tour: one service per clock and watch kind, plus the `agents`
            // package it imports. `monthly` is exercised by lesson 19 instead.
            entry: "tour/daemon.afkd",
            kinds: &["interval", "interval", "daily", "hourly", "fswatch"],
        },
        ExpectedConfig {
            entry: "gallery/02-interval-job/daemon.afkd",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/03-daily-schedule/daemon.afkd",
            kinds: &["daily"],
        },
        ExpectedConfig {
            entry: "gallery/04-hourly-window/daemon.afkd",
            kinds: &["hourly"],
        },
        ExpectedConfig {
            entry: "gallery/05-watch-rebuild/daemon.afkd",
            kinds: &["fswatch"],
        },
        ExpectedConfig {
            entry: "gallery/06-sandbox/daemon.afkd",
            kinds: &["interval", "interval"],
        },
        ExpectedConfig {
            entry: "gallery/07-worktree/daemon.afkd",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/08-service-lifecycle/daemon.afkd",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/09-agent-permissions/daemon.afkd",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/10-shared-proc/daemon.afkd",
            kinds: &["daily", "fswatch"],
        },
        ExpectedConfig {
            entry: "gallery/12-import/daemon.afkd",
            kinds: &["daily"],
        },
        ExpectedConfig {
            entry: "gallery/13-environment/daemon.afkd",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/14-parallel/daemon.afkd",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/15-background-service/daemon.afkd",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/16-control-flow/daemon.afkd",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/19-monthly-report/daemon.afkd",
            kinds: &["monthly", "monthly", "monthly"],
        },
        ExpectedConfig {
            entry: "gallery/20-self-update/daemon.afkd",
            kinds: &["interval", "fswatch"],
        },
        ExpectedConfig {
            entry: "gallery/21-webhook-doorbell/daemon.afkd",
            kinds: &["webhook"],
        },
        ExpectedConfig {
            entry: "gallery/22-on-demand/daemon.afkd",
            kinds: &["manual"],
        },
        ExpectedConfig {
            // The two managed services come before the `manual` controller that
            // drives them by name, so the lesson defines every name above its use.
            entry: "gallery/23-service-control/daemon.afkd",
            kinds: &["interval", "interval", "manual"],
        },
        ExpectedConfig {
            entry: "gallery/24-constants/daemon.afkd",
            kinds: &["interval"],
        },
        ExpectedConfig {
            // Three `interval` copies from the fixed `instances 3` block: the count is
            // pinned here, and the `.<i>` names and instance variables by the lowering
            // (`the_run_corpus_lands_under_each_anchor_per_service` holds them).
            entry: "gallery/25-service-instances/daemon.afkd",
            kinds: &["interval", "interval", "interval"],
        },
        ExpectedConfig {
            entry: "gallery/26-file-guards/daemon.afkd",
            kinds: &["interval"],
        },
        ExpectedConfig {
            entry: "gallery/27-config-reload/daemon.afkd",
            kinds: &["fswatch"],
        },
        ExpectedConfig {
            // The entry declares no service of its own: both come from the `jobs`
            // package its one import loads, so this load covers the package's files.
            entry: "gallery/28-drop-in-directory/daemon.afkd",
            kinds: &["daily", "interval"],
        },
        ExpectedConfig {
            entry: "gallery/29-queue-priority/daemon.afkd",
            kinds: &["interval", "fswatch", "manual"],
        },
    ];

    /// The `examples/` root, anchored at the crate so the walk is hermetic — the
    /// same anchor the example tests have always used.
    const EXAMPLES_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");

    /// Every entry file (`daemon.afkd`) under `examples/`, as a path relative to the
    /// examples root (e.g. `"gallery/02-interval-job/daemon.afkd"`). The walk is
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
                } else if path.file_name().and_then(|n| n.to_str()) == Some("daemon.afkd") {
                    let relative = path.strip_prefix(root).expect("under the examples root");
                    out.insert(relative.to_str().expect("utf-8 path").to_string());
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
        // models; `load`/`validate` do no network, no spawn, no filesystem mutation.

        // (1) Total coverage: the directory and the manifest must name the SAME set of
        // entry files. A new example slipped in untested, or a renamed / deleted one,
        // fails here with the symmetric difference — the reason adding an example
        // costs one manifest line.
        let on_disk = discover_shipped_configs();
        let in_manifest: std::collections::BTreeSet<String> = SHIPPED_EXAMPLES
            .iter()
            .map(|e| e.entry.to_string())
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
        // service, fails here.
        for entry in SHIPPED_EXAMPLES {
            let path = format!("{EXAMPLES_ROOT}/{}", entry.entry);
            let config = load(&path, &ProviderRegistry::builtin())
                .unwrap_or_else(|e| panic!("{} parses: {e:?}", entry.entry));
            validate(&path, &ProviderRegistry::builtin())
                .unwrap_or_else(|e| panic!("{} validates: {e:?}", entry.entry));
            let kinds: Vec<String> = service_plan(&config).map(|d| d.trigger_kind).collect();
            assert_eq!(kinds, entry.kinds, "{} trigger kinds differ", entry.entry);
        }
    }

    #[test]
    fn shipped_top_afkd_lowers_to_the_default_keymap() {
        // The shipped `examples/tour/top.afkd` documents every action AT ITS DEFAULT,
        // so reading it must yield a keymap equal to the stock default — proving the
        // reference file carries no drift from the built-in table. A drifted binding
        // (or a dropped/added action line) reds here. `afkd validate` never reads a
        // `top.afkd`, so this is the file's only load.
        let path = format!("{EXAMPLES_ROOT}/tour/top.afkd");
        let top = afkd_lang::load_top(Path::new(&path), &|_| None)
            .unwrap_or_else(|findings| panic!("top.afkd reads clean: {findings:?}"));
        assert!(
            top.top.is_none(),
            "the tour's client settings stay commented out"
        );
        assert_eq!(top.color_fault, None);
        assert_eq!(top.keymap, afkd_lang::Keymap::default());
    }

    #[test]
    fn the_default_config_template_runs_only_welcome_and_reads_clean() {
        // The embedded `assets/default-config.afkd` is the commented template afkd seeds into
        // the config directory on first run (ADR-0020 §5), in v2 syntax (lang-v2 §3.2). A
        // fresh `afkd` must do ONLY its harmless `welcome` echo — every realistic example is
        // commented out, so nothing can fail on a placeholder by default — through the same
        // load + build path `run` takes. It reads clean with zero edits: no error, no warning,
        // no `REPLACE_ME` outside a comment. And it is text afkd writes to the user's disk, so
        // it holds to the UI-string sweep: no em dash.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/default-config.afkd");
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
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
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

    /// The one-service program whose `s :: service(<kind>)` carries `settings`, with a
    /// `work_dir` and an `on_run` of one command.
    fn service_src(kind: &str, settings: &str) -> String {
        named_service_src("s", kind, settings)
    }

    /// [`service_src`], the service named `name`.
    fn named_service_src(name: &str, kind: &str, settings: &str) -> String {
        let imports = crate::testconfig::kind_imports(kind);
        format!(
            "{imports}\n\n{name} :: service({kind}) {{\n  {settings}\n  \
             work_dir \"/repo\"\n  on_run(run: core.Run) {{\n    $ true\n  }}\n}}\n"
        )
    }

    /// The config of one `s :: service(interval)` whose `work_dir` is `work_dir`.
    fn interval_at(work_dir: &str) -> Config {
        load_src(&format!(
            "import \"core\"; import \"core:interval\"\n\ns :: service(interval) {{\n  every    1s\n  work_dir \"{work_dir}\"\n  \
             on_run(run: core.Run) {{\n    $ true\n  }}\n}}\n"
        ))
    }

    #[test]
    fn validate_report_carries_an_unknown_model_warning_stamped_with_the_path() {
        // A clean config whose only
        // wrinkle is an unrecognized `model` produces ZERO errors and exactly one
        // `UnknownModel` warning in `report.warnings`, its `file` stamped with the root
        // config path (the vendor crate left it empty) so it renders a usable location.
        let (_dir, path) = write_tree(&[(
            "daemon.afkd",
            r#"import "core"; import "core:interval"; import "vendor:claude"

            bot :: agent(claude) { model "opus-4-8" }

            s :: service(interval) {
              every    1s
              work_dir "/repo"
              on_run(run: core.Run) {
                bot <- "x"
              }
            }
            "#,
        )]);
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
        assert_eq!(model, "opus-4-8");
        assert_eq!(suggestion.as_deref(), Some("claude-opus-4-8"));
        assert_eq!(file, &path, "the wiring seam stamped the root config path");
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
            "import \"core\"; import \"core:manual\"\n\nalpha :: service(manual) {\n  work_dir \"/srv/shared\"\n  \
             on_run(run: core.Run) {\n    $ true\n  }\n}\n",
        );
        let central = load_src(
            r#"import "core"; import "core:manual"

            daemon {
              runs_dir "/central"
            }

            alpha :: service(manual) {
              work_dir "/srv/shared"
              on_run(run: core.Run) {
                $ true
              }
            }

            beta :: service(manual) {
              work_dir "/srv/shared"
              on_run(run: core.Run) {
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

        // A `keep_runs on_fail` service's **live** scratch anchors on the OS temp dir with the
        // same segment encoding, `runs_dir`-blind; the fault-relocation destination is still
        // the `runs_dir` base.
        let ephemeral = deploy_tree("keep_runs on_fail");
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

        // A package's service with `instances 3` runs copies `.0 … .2`, copy 0 included, each
        // under the one `pkg.name` segment (lang-v2 §3.6) under either anchor, carrying its own
        // index and the copy count — the `hash % COUNT == INSTANCE` sharding those exist for.
        let tree = |daemon: &str| {
            load_tree(&[
                ("daemon.afkd", format!("\n\nimport \"selfdev\"\n{daemon}")),
                (
                    "selfdev/selfdev.afkd",
                    "import \"core\"; import \"core:manual\"\n\ndevelop :: service(manual) {\n  instances 3\n  \
                     on_run(run: core.Run) {\n    $ true\n  }\n}\n"
                        .to_string(),
                ),
            ])
        };
        let copies = tree("");
        let relocated = tree("\ndaemon {\n  runs_dir \"/central\"\n}\n");
        assert_eq!(copies.services.len(), 3);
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
            assert_eq!(
                env("AFKD_INSTANCE_COUNT"),
                Some("3".to_string()),
                "{}",
                svc.name
            );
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
            ctx: &factories::ServiceCtx,
            groups: &Arc<ChildProcessGroups>,
        ) -> Result<factories::BuiltTrigger, ConfigError> {
            HANDED.with(|handed| handed.borrow_mut().push(Arc::clone(&ctx.service_roster)));
            let Some(TriggerProvision::Builtin(manual)) =
                ProviderRegistry::builtin().trigger(MANUAL_KIND)
            else {
                unreachable!("`manual` is compiled in")
            };
            manual(settings, ctx, groups)
        }
        let config = load_tree(&[
            ("daemon.afkd", "\n\nimport \"selfdev\"\n"),
            (
                "selfdev/selfdev.afkd",
                r#"import "core"; import "core:manual"

                develop :: service(manual) {
                  instances 3
                  on_run(run: core.Run) {
                    $ true
                  }
                }

                discuss :: service(manual) {
                  on_run(run: core.Run) {
                    $ true
                  }
                }
                "#,
            ),
        ]);
        let providers = ProviderRegistry::builtin().with_trigger(MANUAL_KIND, recording);
        let built = |pass: &str| {
            let handed = HANDED.with(|handed| handed.take());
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

        let (findings, _warnings) =
            collect_wiring_errors(&providers, &config, Path::new("/etc/afkd.conf"));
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
                "daemon.afkd",
                "\n\nimport \"deploy\"\n\ndaemon {\n  runs_dir \"/central\"\n}\n".to_string(),
            ),
            (
                "deploy/deploy.afkd",
                format!(
                    "import \"core\"; import \"core:interval\"\n\nnightly :: service(interval) {{\n  every 1s\n  {settings}\n  \
                     on_run(run: core.Run) {{\n    $ true\n  }}\n}}\n"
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
            r#"import "core"; import "core:interval"; import "core:manual"

            work :: service(manual) {
              work_dir "/repo"
              on_run(run: core.Run) {
                $ a
                $ b
              }
            }

            tick :: service(interval) {
              every 5s
              on_run(run: core.Run) {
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
                ("work".to_string(), "manual".to_string()),
                ("tick".to_string(), "interval".to_string())
            ]
        );
        assert_eq!(
            service_plan(&cfg).next().map(|d| d.working_location),
            Some(PathBuf::from("/repo"))
        );
        match plan_run(&cfg) {
            RunPlan::Describe(lines) => assert_eq!(lines.len(), 2),
            other => panic!("expected describe, got {other:?}"),
        }
    }

    #[test]
    fn wrap_service_sandbox_leaves_an_empty_body_unwrapped() {
        // The helper seam, called directly because it is the ONE path all three call
        // sites take — `init`, `cleanup`, and the trigger body, the last of which the
        // built `SupervisedService` does not expose (it moves into `ServiceDef`). An
        // empty `run { }` under the property therefore produces no sandbox for the
        // interpreter to enter, so no `[sbox] enter`/`leave` pair is narrated into a
        // `run.log` and no `sandbox` node is opened into a `trace.jsonl`.
        let code = afkd_engine::testutil::shell_body("echo 'r — 実行'")
            .code()
            .cloned()
            .map(Arc::new);
        let locked = Some("locked".to_string());

        let empty = wrap_service_sandbox(&locked, &None);
        assert!(
            empty.is_empty() && empty.sandbox().is_none(),
            "an empty body under `sandbox NAME` stays empty: {empty:?}"
        );
        // Parity: the same property over real code still confines it, so the empty arm
        // cannot over-apply.
        let wrapped = wrap_service_sandbox(&locked, &code);
        assert_eq!(wrapped.sandbox(), Some("locked"));
        assert_eq!(wrapped.code(), code.as_deref());
        // Parity: the unsandboxed arm is untouched on both shapes.
        assert_eq!(wrap_service_sandbox(&None, &None), Body::default());
        assert_eq!(wrap_service_sandbox(&None, &code), Body::new(code.clone()));
    }

    // --- ADR-0047 `auto`: the two non-fatal pool warnings ----------------------

    #[test]
    fn the_pool_warning_names_only_an_auto_pool() {
        // ADR-0047 `auto`: an `instances auto` pool behind a kind that claims nothing earns a
        // non-fatal warning naming *which* service and *why*, sited at the authored block
        // header (`Service` carries no `instances` line, and the header is what the operator
        // edits) and stamped with the root config path like every other wiring warning. It
        // keys on `pool`, not on `instances`: a fixed count expands at load and leaves nothing
        // behind, so neither it nor a plain service on a timer or a lane earns a word.
        let pool_warnings = |decl: &str, settings: &str| {
            let config = load_src(&format!(
                "import \"core\"; import \"core:interval\"\n\n{decl}\n\nbosse :: service(interval) {{\n  every 1m\n  \
                 {settings}\n  on_run(run: core.Run) {{\n    $ true\n  }}\n}}\n"
            ));
            let (_findings, warnings) = collect_wiring_errors(
                &ProviderRegistry::builtin(),
                &config,
                Path::new("/etc/afkd.conf"),
            );
            warnings
                .into_iter()
                .filter(|w| matches!(w, ConfigWarning::AutoInstancesWithoutClaims { .. }))
                .collect::<Vec<_>>()
        };

        let warnings = pool_warnings("", "instances auto");
        let [warning] = &warnings[..] else {
            panic!("one warning: {warnings:?}");
        };
        let ConfigWarning::AutoInstancesWithoutClaims {
            service,
            kind,
            line,
            file,
        } = warning
        else {
            unreachable!("filtered to AutoInstancesWithoutClaims");
        };
        assert_eq!(
            (service.as_str(), kind.as_str(), *line, file.as_path()),
            ("bosse", "interval", 5, Path::new("/etc/afkd.conf"))
        );
        assert!(warning.card_body().contains("bosse"));
        assert!(warning.location().starts_with("/etc/afkd.conf:"));

        for (decl, settings) in [
            ("", ""),
            ("", "instances 3"),
            ("lane :: queue", "instances 3; queue lane"),
        ] {
            assert!(
                pool_warnings(decl, settings).is_empty(),
                "{decl} {settings}"
            );
        }
    }

    #[test]
    fn docs_triggers_section_covers_every_v2_trigger_kind() {
        // The trigger reference must document exactly the compiled-in kind set of the
        // language it describes: no missing kind (a born-incomplete reference) and no
        // stale or renamed one. Slice the `## Triggers` section and compare its
        // `### \`<kind>\`` headings against config language v2's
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
    fn grammar_covers_the_full_dsl_vocabulary() {
        // The VS Code syntax grammar — which the site's highlighters read unchanged — is a
        // hand-transcribed second copy of the language's vocabulary; nothing else in the
        // tree reads it, so a new reserved word can ship without ever touching it and CI
        // stays green (the config just fails to highlight). This guard closes that gap: it
        // diffs the *union* of the language's own word tables — §2.5's reserved words
        // (`afkd_lang::reserved_words`) and the compiled-in agent and trigger kinds
        // (`afkd_lang::schema`) — against the *union* of literal words in the grammar's
        // vocabulary rules, and reds on any drift in either direction. Add a reserved word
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

        let grammar_src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tools/vscode-afkd/syntaxes/afkd.tmLanguage.json"
        ))
        .expect("the VS Code grammar");
        let grammar: serde_json::Value =
            serde_json::from_str(&grammar_src).expect("the grammar is valid JSON");

        // Rules that paint comments, literals, embedded text or names by their shape, not
        // vocabulary: their groups are units, captures or escapes, never words. Everything
        // else is a vocabulary rule whose parenthesised alternations are keyword literals.
        // This by-name list is the one place the guard couples to the grammar's structure
        // — stable, semantic names.
        const NON_VOCAB_RULES: &[&str] = &[
            "shebang",
            "block-comment",
            "line-comment",
            "shell-line",
            "backtick-string",
            "string",
            "escape",
            "escape-interp",
            "interpolation",
            "interpolation-braces",
            "declaration",
            "duration",
            "number",
            "constant-name",
            "type-name",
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

        // The authoritative vocabulary, derived from the language's own tables: every
        // reserved word, each of which the checker's own predicate must agree is one
        // (so the list cannot drift from what `is_reserved_word` refuses), the
        // compiled-in kinds a `service(kind)` / `agent(kind)` names, and the names the
        // std imports bind (`core`, `fs`, `daemon`, …), which are not reserved.
        let reserved = afkd_lang::reserved_words();
        assert!(!reserved.is_empty(), "the language reserves no words");
        let mut authoritative: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        for word in reserved {
            assert!(
                afkd_lang::is_reserved_word(word),
                "`{word}` is listed as reserved but the checker does not refuse it"
            );
            authoritative.insert(word.to_string());
        }
        for kind in afkd_lang::schema::AGENT_KINDS
            .iter()
            .chain(&afkd_lang::schema::TRIGGER_KINDS)
        {
            authoritative.insert(kind.to_string());
        }
        for name in afkd_lang::std_names() {
            authoritative.insert(name.to_string());
        }

        // The Proof direction: a reserved word or kind the grammar does not highlight.
        let missing: Vec<&String> = authoritative.difference(&grammar_words).collect();
        assert!(
            missing.is_empty(),
            "reserved words or kinds are not highlighted by the VS Code grammar (add them \
             to tools/vscode-afkd/syntaxes/afkd.tmLanguage.json): {missing:?}"
        );
        // The staleness direction: a grammar word the language no longer has.
        let stale: Vec<&String> = grammar_words.difference(&authoritative).collect();
        assert!(
            stale.is_empty(),
            "the VS Code grammar highlights words the language does not reserve \
             (remove them from tools/vscode-afkd/syntaxes/afkd.tmLanguage.json, or \
             allowlist them in this test if deliberate): {stale:?}"
        );
    }

    #[test]
    fn skill_prep_resolves_project_then_user_then_embed() {
        // The assembled skill-prep config (ADR-0017 §4/§5/§8, ADR-0062, ADR-0075). Each
        // registered worker kind maps to the staging subdir its provider declares, and an
        // unknown kind to none — a registered kind missing here would make its agents'
        // `skills` a silent no-op. A name then resolves from the first tier that holds it:
        // the project's `<work_dir>/.afkd/skills` (ADR-0019's namespace, which does NOT
        // move), then the user tier `<config dir>/skills` — `$AFKD_HOME/skills`, flat, when
        // the override is set — then the compiled-in embed. An absent tier is skipped
        // silently (the bootstrap never creates the user one), and a name no tier holds is
        // dropped.
        use afkd_engine::skills::SkillSource;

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
                .map(|skill| skill.source)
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
        assert_eq!(
            resolve(&[("HOME", home)], no_project, "telegram"),
            [SkillSource::Bundled],
            "with nothing planted, a bundled name resolves from the embed"
        );

        let user = tempfile::tempdir().expect("tempdir");
        let user_skill = user_skills_in(user.path()).join("telegram");
        plant(&user_skill);
        let home = user.path().to_str().expect("utf8");
        assert_eq!(
            resolve(&[("HOME", home)], no_project, "telegram"),
            [SkillSource::Root(user_skill)],
            "the user tier shadows the embed"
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
            [SkillSource::Root(override_skill)],
            "the user tier follows `$AFKD_HOME`, flat"
        );

        let project = tempfile::tempdir().expect("tempdir");
        let project_skill = project.path().join(".afkd/skills/dup/skill");
        plant(&project_skill);
        plant(&user_skills_in(user.path()).join("dup/skill"));
        assert_eq!(
            resolve(&[("HOME", home)], project.path(), "dup/skill"),
            [SkillSource::Root(project_skill)],
            "the project tier shadows the user tier"
        );
        assert!(
            resolve(&[("HOME", home)], project.path(), "nonexistent/skill").is_empty(),
            "a name no tier holds is dropped"
        );
    }

    #[test]
    fn uses_in_sandbox_reads_every_sandbox_v2_code_names() {
        // A v2 body confines through `with sandbox(…)`, which is code, not an `in_sandbox`
        // step. Each service reaches its sandbox another way: straight in the slot, two
        // procs down, through a proc's `core.Sandbox` parameter (the sandbox is written
        // only at the call site), in an `else`, in `on_stop` alone, and in a `parallel
        // for` branch. Every one applies a sandbox, so every one must read as confined —
        // an under-report runs it unconfined (ADR-0011 §5).
        let cfg = load_src(
            r#"import "core"; import "core:interval"

            jail :: sandbox { network none; read_write [ "/tmp" ]; read_only [ "/usr" ] }
            other :: sandbox { network host }

            inner :: proc() {
              with sandbox(jail) {
                $ echo "ünïcode — inner" > ok.txt
              }
            }
            outer :: proc() {
              inner()
            }
            boxed :: proc(s: core.Sandbox) {
              with sandbox(s) {
                $ true
              }
            }

            direct :: service(interval) {
              every 1s
              on_run(run: core.Run) {
                $ echo before
                with sandbox(jail) {
                  $ echo OK > ok.txt
                }
              }
            }
            via_proc :: service(interval) {
              every 1s
              on_run(run: core.Run) {
                outer()
              }
            }
            via_param :: service(interval) {
              every 1s
              on_run(run: core.Run) {
                boxed(other)
              }
            }
            in_else :: service(interval) {
              every 1s
              on_run(run: core.Run) {
                if sh("true").ok {
                  $ true
                } else {
                  with sandbox(jail) {
                    $ true
                  }
                }
              }
            }
            in_on_stop :: service(interval) {
              every 1s
              on_run(run: core.Run) {
                $ true
              }
              on_stop() {
                with sandbox(jail) {
                  $ echo torn >> cleanup.txt
                }
              }
            }
            in_parallel_for :: service(interval) {
              every 1s
              on_run(run: core.Run) {
                parallel for x in [ "a", "b" ] {
                  with sandbox(jail) {
                    $ true
                  }
                }
              }
            }
            unconfined :: service(interval) {
              every 1s
              on_run(run: core.Run) {
                $ echo "no sandbox here"
              }
            }
            "#,
        );
        let by_name = |n: &str| cfg.services.iter().find(|s| s.name == n).unwrap();
        let registry = sandbox_registry(&cfg.sandboxes);
        for name in [
            "direct",
            "via_proc",
            "via_param",
            "in_else",
            "in_on_stop",
            "in_parallel_for",
        ] {
            assert!(
                uses_in_sandbox(&cfg, by_name(name), &registry),
                "{name} applies a sandbox but reads as unconfined"
            );
        }
        assert!(!uses_in_sandbox(&cfg, by_name("unconfined"), &registry));
        // The registry it reads is key-blind (ADR-0015 §2): each defined name paired with its
        // opaque policy tree, moved whole.
        assert_eq!(
            registry
                .iter()
                .map(|(name, policy)| (name.as_str(), policy.policy()))
                .collect::<Vec<_>>(),
            [
                ("jail", &cfg.sandboxes[0].policy),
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
        assert_eq!(names("direct"), vec!["jail"]);
        assert_eq!(names("via_proc"), vec!["jail"]);
        assert_eq!(names("via_param"), vec!["other"]);
    }

    /// Build a config's service graph and walk it for host requirements — the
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
        // applies it: the `sandbox` setting (folded in from the config, so a service whose
        // slots are all empty still probes), or a `with sandbox(…)` scope after an unconfined
        // command. Defining a sandbox is not confinement (ADR-0015 §2), triggers declare
        // nothing, and identical requirements de-duplicate across nodes.
        let sandboxed = |setting: &str, body: &str| {
            format!(
                "import \"core\"; import \"core:interval\"\n\n\
                 repo_only :: sandbox {{ network none; read_write [ \"/repo\" ] }}\n\n\
                 a :: service(interval) {{\n  every 1s\n  work_dir \"/repo\"\n  {setting}\n  \
                 on_run(run: core.Run) {{\n    {body}\n  }}\n}}\n"
            )
        };
        let agent = |vendor: &str, settings: &str| {
            format!(
                "import \"core\"; import \"core:interval\"; import \"vendor:{vendor}\"\n\n\
                 coder :: agent({vendor}) {{ {settings} }}\n\n\
                 tick :: service(interval) {{\n  every 1s\n  on_run(run: core.Run) {{\n    \
                 coder <- \"hi\"\n  }}\n}}\n"
            )
        };
        let two_on_one = format!(
            "{}\nb :: service(interval) {{\n  every 1s\n  work_dir \"/repo\"\n  sandbox repo_only\n  \
             on_run(run: core.Run) {{\n    $ true\n  }}\n}}\n",
            sandboxed("sandbox repo_only", "$ true")
        );
        type Names = &'static [&'static str];
        let rows: [(&str, String, Names, Names, Names); 8] = [
            ("a claude agent", agent("claude", ""), &["claude"], &[], &[]),
            (
                "a codex agent",
                agent("codex", "model \"gpt-5.1-codex\"; effort high"),
                &["codex"],
                &["claude"],
                &[],
            ),
            (
                "the sandbox setting",
                sandboxed("sandbox repo_only", "$ true"),
                &[],
                &[],
                &["repo_only"],
            ),
            (
                "the setting over empty bodies",
                sandboxed("sandbox repo_only", ""),
                &[],
                &[],
                &["repo_only"],
            ),
            (
                "a `with sandbox` scope",
                sandboxed(
                    "",
                    "$ echo before\n    with sandbox(repo_only) {\n      $ echo OK > ok.txt\n    }",
                ),
                &[],
                &[],
                &["repo_only"],
            ),
            (
                "a defined but unapplied sandbox",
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
                "two services on one sandbox",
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
            r#"import "core"; import "core:interval"; import "vendor:claude"

            a :: agent(claude) {{ skills [ "forge", "other" ] }}

            s :: service(interval) {{
              every    1s
              work_dir "{}"
              on_run(run: core.Run) {{
                a <- "x"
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

    // --- ADR-0017 §5: an unresolvable `skills` name (validate warns / doctor fails) ---

    /// The live case, verbatim: an agent declaring the namespaced near-miss
    /// `telegram/commenting` of the bundled `telegram`, with the given `work_dir`.
    fn unbundled_skill_src(work_dir: &std::path::Path) -> String {
        format!(
            "import \"core\"; import \"core:interval\"; import \"vendor:claude\"\n\n\
             bot :: agent(claude) {{ skills [ \"telegram/commenting\" ] }}\n\n\
             discuss :: service(interval) {{\n\
             \x20 every    1s\n\
             \x20 work_dir \"{}\"\n\
             \x20 on_run(run: core.Run) {{\n\
             \x20   bot <- \"x\"\n\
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
            root.join("skills/telegram/commenting/SKILL.md")
                .display()
                .to_string()
        };
        let manifest = tier(&afkd_home);
        let project = tier(&elsewhere.path().join(".afkd"));

        let prior = swap_afkd_home(Some(&afkd_home.display().to_string()), None);
        let claude = gather_for(&unbundled_skill_src(elsewhere.path()));
        let codex = gather_for(
            &unbundled_skill_src(elsewhere.path())
                .replace("agent(claude)", "agent(codex)")
                .replace("vendor:claude", "vendor:codex"),
        );
        let coincident = gather_for(&unbundled_skill_src(work.path()));
        restore_home(prior);

        for (what, reqs) in [("claude", &claude), ("codex", &codex)] {
            let findings = skill_findings(reqs);
            let [(target, outcome, reason)] = &findings[..] else {
                panic!("{what}: one declared skill ⇒ one row: {reqs:?}");
            };
            assert_eq!(target, "telegram/commenting");
            assert_eq!(*outcome, ProbeOutcome::NotReady, "{what}");
            for named in [project.as_str(), manifest.as_str(), "the bundled skills"] {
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
    fn bundled_membership_agrees_across_the_validate_and_doctor_paths() {
        // The two surfaces fold the SAME datum — "does the embed carry this name" —
        // through two paths: the static pass's `is_bundled_skill` and the declaration's
        // `SkillPrep::is_bundled` over the injected embed. A drift between them would
        // make `validate` warn about a name `doctor` calls bundled (or worse, the
        // reverse). Compared as VALUES over one adversarial fixture list, not against
        // hand-written expectations.
        let config = load_src(&service_src("interval", "every 1s"));
        let prep = skill_prep_for(&config.services[0], &ProviderRegistry::builtin());
        for name in [
            "telegram",             // really bundled
            "telegram/commenting",  // the live typo: a namespaced near-miss
            "telegram\\commenting", // the other separator the flatten maps
            "校閲/査読",            // unicode/wide
            "",                     // empty
            &"a".repeat(512),       // very long
        ] {
            assert_eq!(
                is_bundled_skill(name),
                prep.is_bundled(name),
                "the validate and doctor paths disagree on `{name}`",
            );
        }
        // …and the fixture is not vacuous: it holds both answers.
        assert!(is_bundled_skill("telegram"));
        assert!(!is_bundled_skill("telegram/commenting"));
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
            r#"import "core"; import "core:interval"; import "vendor:claude"

            a :: agent(claude) {{ skills [ "broken" ] }}

            s :: service(interval) {{
              every    1s
              work_dir "{}"
              on_run(run: core.Run) {{
                a <- "x"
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
    fn bundled_skill_python_is_stdlib_only() {
        // The passes-clean half (ADR-0044): every `*.py` in the compiled-in
        // bundled skills imports only allowlisted stdlib modules. Runs over the embed
        // (`bundled_skills()`), so it needs no on-disk dependency and rides the normal
        // `cargo test --locked` path.
        //
        // First the parser, over one planted fixture that uses every form it handles, each
        // carrying a non-stdlib module where the form can: only the first dotted segment
        // survives, an ` as` alias is dropped, a comma list splits, `from a.b import c`
        // reduces to `a`, and a relative import contributes nothing. A gate whose parser
        // missed a form would pass every skill vacuously.
        let planted = "\
import json
import requests.adapters as ra
import os, yaml
from bs4 import BeautifulSoup
from urllib.request import urlopen
from . import helper
";
        assert_eq!(
            non_allowlisted_imports(planted, PY_STDLIB_ALLOWLIST),
            ["requests", "yaml", "bs4"]
        );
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
        // Per row: the default config is `<config dir>/daemon.afkd`, or the structured
        // `HomeUnset` fault the CLI renders through the config banner; and all seven
        // per-daemon state files resolve under the state directory and nowhere else, the run
        // corpus moving **with** them. Three of the leaves (`claims.json`,
        // `codex-sessions.json`, `due.json`) are only materialised by a real forge claim,
        // codex conversation or `catch_up` timer, so this is where their placement is pinned.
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
                (Some(dir), Ok(path)) => assert_eq!(path, dir.join("daemon.afkd"), "{anchors:?}"),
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
        let config = config_dir.join("daemon.afkd");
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
        std::fs::write(edited_dir.join("daemon.afkd"), "# my own edited config\n").expect("write");
        bootstrap_into(&edited_dir).expect("bootstrap over an existing config");
        assert_eq!(
            std::fs::read_to_string(edited_dir.join("daemon.afkd")).unwrap(),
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

    // --- ADR-0062 amendment: `afkd unpack-skills` --------------------------------

    #[test]
    fn unpack_skills_fills_an_empty_tier_with_executable_helpers() {
        // `afkd unpack-skills` (ADR-0062 amendment), the explicit ownership path that replaced
        // the reconcile tier: into an empty user tier — one the user made, or cleared out;
        // git-clone semantics refuse only a NON-empty one — it writes every bundled skill,
        // manifest present and helper scripts executable, and reports the dest and count.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let home = tempfile::TempDir::new().expect("tempdir");
        let skills = user_skills_in(home.path());
        std::fs::create_dir_all(&skills).expect("pre-create an empty skills tier");
        let prior = swap_home(home.path().to_str());
        let report = unpack_skills();
        restore_home(prior);

        let report = report.expect("unpack into an empty tier succeeds");
        assert_eq!(report.dest, skills);
        assert_eq!(
            report.count,
            bundled_skills().len(),
            "every bundled skill is unpacked"
        );
        let telegram = skills.join("telegram");
        assert!(
            telegram.join("SKILL.md").is_file(),
            "the manifest is unpacked"
        );
        for helper in ["send_message.py", "list_messages.py"] {
            let mode = std::fs::metadata(telegram.join(helper))
                .expect("the helper is unpacked")
                .permissions()
                .mode();
            assert!(
                mode & 0o111 != 0,
                "{helper} must be executable (mode {mode:o})"
            );
        }
    }

    // --- ADR-0028 cold reload: build_reload + confiner-presence guard ----------

    /// A shared-lane config: one declaration reached three ways — bare from inside its
    /// own package, qualified from outside, and qualified with no `priority` at all —
    /// carrying all three levels between them. The lowering stores every reference
    /// resolved, so the app must key its registry on one string and hand all three
    /// services one slot while each keeps its own level. `declaration` is the queue's.
    fn shared_lane_config(declaration: &str, unqueued: bool) -> [(&'static str, String); 2] {
        let unqueued = match unqueued {
            true => {
                "unqueued :: service(interval) {\n  every 1s\n  work_dir \"/repo\"\n  \
                     on_run(run: core.Run) {\n    $ true\n  }\n}\n"
            }
            false => "",
        };
        [
            (
                "daemon.afkd",
                format!(
                    r#"import "core"; import "core:interval"

                    import "ops"

                    b :: service(interval) {{
                      every    1s
                      work_dir "/repo"
                      queue    ops.heavy
                      priority low
                      on_run(run: core.Run) {{
                        $ true
                      }}
                    }}

                    plain :: service(interval) {{
                      every    1s
                      work_dir "/repo"
                      queue    ops.heavy
                      on_run(run: core.Run) {{
                        $ true
                      }}
                    }}
                    {unqueued}"#
                ),
            ),
            (
                "ops/ops.afkd",
                format!(
                    r#"import "core"; import "core:interval"

                    {declaration}

                    a :: service(interval) {{
                      every    1s
                      work_dir "/repo"
                      queue    heavy
                      priority high
                      on_run(run: core.Run) {{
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
        // A bare reference from inside the
        // package and a qualified one from outside resolve to `ops.heavy`, and that is only
        // worth anything if they then land on the same `Arc<QueueSlot>` — pointer identity is
        // the exclusion (the trap the `in_sandbox` registry falls into is resolving at load
        // and looking the *written* name up at run time). The level survives load → build
        // and lands on the `Lane` the engine gates on, *without* splitting the lane. The registry is keyed on the resolved name
        // alone, so `high`, `low` and a level-less `normal` are three places in one line —
        // which is the only arrangement in which a priority means anything at all.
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
        for (name, expected) in [
            ("ops.a", QueuePriority::High),
            ("b", QueuePriority::Low),
            ("plain", QueuePriority::Normal),
        ] {
            let lane = lane_of(name);
            assert_eq!(lane.priority(), expected, "`{name}`'s level");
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
            queues.slot("ops.heavy").capacity(),
            3,
            "boot never applied the declared capacity"
        );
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
    fn build_reload_hands_out_the_configs_warnings() {
        // The daemon side of `afkd reload`'s warnings: a config that loads with one — a
        // queue paused at capacity 0, in a file of main beside the entry file — builds
        // Ready and hands the warning out for the reload frame, located in the file it is
        // about.
        let (dir, path) = write_tree(&[
            ("daemon.afkd", service_src("interval", "every 1s")),
            ("queues.afkd", "hold :: queue { capacity 0 }\n".to_string()),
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
            ReloadBuild::Ready {
                services, warnings, ..
            } => {
                assert_eq!(services.len(), 1, "the warning is non-fatal");
                let warned: Vec<(&Path, usize, &str)> = warnings
                    .iter()
                    .map(|w| match w {
                        ConfigWarning::Lang {
                            file,
                            line,
                            message,
                            ..
                        } => (file.as_path(), *line, message.as_str()),
                        other => panic!("not a load warning: {other}"),
                    })
                    .collect();
                assert_eq!(
                    warned,
                    vec![(
                        dir.path().join("queues.afkd").as_path(),
                        1,
                        "queue \"hold\" is paused at capacity 0"
                    )]
                );
            }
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
        let sandboxed = r#"import "core"; import "core:interval"

            repo_only :: sandbox { network none; read_write [ "/repo" ] }

            s :: service(interval) {
              every    1s
              work_dir "/repo"
              sandbox  repo_only
              on_run(run: core.Run) {
                $ true
              }
            }
            "#
        .to_string();
        let unconfined = service_src("interval", "every 1s");
        let bwrap = || ChildProcessGroups::with_confiner(Box::new(afkd_bwrap::BwrapConfiner));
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
            let (_dir, path) = write_tree(&[("daemon.afkd", src.clone())]);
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

    /// A realistic provider manifest for the wiring tests: a forge-shaped main trigger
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
  type = "string"
  required = true

  [[kind.setting]]
  name = "team"
  type = "string"
  required = true

  [[kind.setting]]
  name = "poll_interval"
  type = "duration"

  [[kind.setting]]
  name = "label"
  type = "list[string]"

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
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().expect("tempdir");
        let root = config_dir_in(home.path()).join(paths::PLUGINS_SUBDIR_LEAF);
        for (name, proto) in [("linear", 2), ("aa", 3), ("zed", 4)] {
            std::fs::create_dir_all(root.join(name)).expect("plugin dir");
            std::fs::write(
                root.join(name).join(plugins::MANIFEST_FILENAME),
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

        let manifest = |name: &str| root.join(name).join(plugins::MANIFEST_FILENAME);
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
                    "declares plugin protocol 3; this afkd requires manifest v2 (proto = 2)"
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
                    problem: "declares plugin protocol 3; this afkd requires manifest v2 \
                              (proto = 2)"
                        .to_string(),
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

    /// The keyless-gate refusal speaks v2: the only source of a `@{run:thread}` in a
    /// setting is `session per_claim`, so the message names that session, never the
    /// internal session-key template it lowers to.
    #[test]
    fn a_per_claim_session_under_a_keyless_trigger_names_the_v2_session() {
        use afkd_lang::SettingsEntry;

        let agent = Agent {
            name: "reviewer".to_string(),
            namespace: String::new(),
            line: 2,
            worker_kind: "claude".to_string(),
            timeout: std::time::Duration::from_secs(1),
            skills: Vec::new(),
            settings: SettingsTree::from_entries(vec![SettingsEntry {
                key: "session".to_string(),
                line: 3,
                value: Some(SettingsValue::Scalar("@{run:thread}".to_string())),
                block: None,
            }]),
            plugin_settings: Vec::new(),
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
        assert!(text.contains("a `per_claim` session"), "{text}");
        assert!(text.contains("the `daily` trigger claims none"), "{text}");
        assert!(text.contains("drop `session per_claim`"), "{text}");
        assert!(!text.contains("run:thread"), "{text}");
    }
}
