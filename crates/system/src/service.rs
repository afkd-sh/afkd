//! The [`StepsRunner`] adapter bridging a trigger to the engine interpreter.
//!
//! A [`ServiceRunner`] owns one service's effectful seams (worker, command
//! runner, filesystem, worktrees) plus its proc/agent registries and its
//! `on_trigger` body. Each run derives a per-run context from the trigger's base
//! context and runs the service's code once.
//!
//! How the per-run scratch directory is chosen depends on the trigger (its
//! [`ScratchPolicy`]):
//! - [`ScratchPolicy::PerRunSubdir`] (the keyless triggers — interval/daily/hourly/
//!   fswatch/monthly and manual `t`): the base scratch is a shared *root*, so each run
//!   mints a fresh per-run subdirectory under it named by the [`run_id`] grammar
//!   (ADR-0050 §5) off the runner's naming clock — created here, along with the
//!   `run.log` it holds, teed off the per-service sink: the effects this layer adds.
//! - [`ScratchPolicy::CallerPrepared`] (the forge/card-board triggers): the trigger
//!   has already prepared a per-unit-attempt scratch directory (named by the same §5
//!   grammar) and written the task text into it — and opened its own `run.log` — so
//!   the runner uses the base context verbatim.
//!
//! It implements an engine seam using engine types; no control-flow *logic*
//! lives here, only the per-run setup the pure interpreter cannot do itself.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use afkd_engine::action::{NoPluginCalls, PluginCalls};
use afkd_engine::active_runs::ActiveRuns;
use afkd_engine::clock::Clock;
use afkd_engine::context::{RunContext, RunToken, ENV_SCRATCH_DIR};
use afkd_engine::eval::Interpreter;
use afkd_engine::filesystem::FileSystem;
use afkd_engine::log::{JsonlTraceSink, RunFileLog, RunFileTee};
use afkd_engine::logclock::LogClock;
use afkd_engine::queue::QueueRegistry;
use afkd_engine::run_id::{run_id, RunKind};
use afkd_engine::sandbox::SandboxPolicy;
use afkd_engine::signal::Signal;
use afkd_engine::skills::SkillPrep;
use afkd_engine::step::{Body, RunFacts, StepsRunner};
use afkd_engine::worker::Worker;
use afkd_lang::{Agent, EnvBinding, Workflow};

use crate::clock::SystemClock;
use crate::command::ShellCommandRunner;
use crate::fs::{dispose_run_dir, RealFileSystem};
use crate::logclock::SystemLogClock;
use crate::prefix::LinePrefix;
use crate::subprocess::ChildProcessGroups;
use crate::wallclock::SystemWallClock;
use crate::worktree::GitWorktrees;

/// How [`ServiceRunner`] obtains each run's per-run scratch directory.
pub enum ScratchPolicy {
    /// Mint a fresh per-run subdirectory under the base scratch root, naming it
    /// with the [`run_id`] grammar (ADR-0050 §5) off the runner's naming clock —
    /// the keyless path (interval/daily/hourly/fswatch/monthly, and manual `t`).
    PerRunSubdir {
        /// Whether this is the manual `t` trigger, so the name carries `-m` in the
        /// attempt slot (ADR-0050 §6a). The other keyless triggers set `false` and
        /// get the bare `<yymmdd>-<hhmmss>` case.
        manual: bool,
    },
    /// Use the base context verbatim: the caller already prepared a unique
    /// per-run scratch directory and its contents (the card-board trigger).
    CallerPrepared,
}

/// The service's "program" handed to a [`ServiceRunner`]: the per-run body plus
/// the proc/agent registries its code resolves names against. Grouped so the
/// three values that always travel together into a runner stay together at the
/// call site (and keep the constructors under the positional-argument limit).
pub struct ServiceDef {
    /// The `on_trigger` body run once per trigger run (ADR-0012 §2).
    pub on_trigger: Body,
    /// The procs a call resolves by identity.
    pub workflows: Vec<Workflow>,
    /// The agents a send resolves by name.
    pub agents: Vec<Agent>,
    /// The service-level `env { … }` baseline bindings (ADR-0023), merged onto
    /// every run's context beneath any enclosing `with env.vars` scope. Empty for a
    /// service with no `env` block.
    pub env: Vec<EnvBinding>,
}

/// Drives one service's code on each trigger run.
pub struct ServiceRunner {
    worker: Arc<dyn Worker + Send + Sync>,
    commands: ShellCommandRunner,
    fs: RealFileSystem,
    worktrees: GitWorktrees,
    /// The shared child process-group adapter, doubling as the engine's
    /// [`afkd_engine::process::ProcessGroups`] seam so the interpreter can cut
    /// an over-running agent run short on its deadline (ADR-0006 OQ1).
    process_groups: Arc<ChildProcessGroups>,
    /// The clock seam handed to the interpreter (ADR-0009 §8). The real
    /// [`SystemClock`] is stateless, so one shared instance serves every run; a
    /// future `sleep` step waits on it. Slice-A plumbing: no current step reads
    /// it.
    clock: SystemClock,
    /// The wall reading `time.now` takes beside `clock` (lang-v2 §14.8), in the daemon's
    /// own zone; stateless like `clock`.
    unix_clock: SystemWallClock,
    workflows: Vec<Workflow>,
    agents: Vec<Agent>,
    /// The service's per-run body — the `on_trigger` block (ADR-0012 §2), run
    /// once each time the trigger runs. The once-per-lifetime `init`/`cleanup`
    /// bodies are handed to [`StepsRunner::run_body`] directly by the supervisor
    /// and are not stored here.
    on_trigger: Body,
    scratch: ScratchPolicy,
    /// Whether a **successful** keyless run keeps its per-run `<run-id>/` scratch dir
    /// (the `persist_runs` service key). `true` by default (every run persists, today's
    /// behaviour); `false` makes [`Self::run_once_facts`] delete the dir it minted once
    /// the run ends in success, while a **faulted** run is always kept for debugging.
    /// Read on every run — the wiring re-points it per service via
    /// [`Self::with_persist_runs`]. Gated on the keyless [`ScratchPolicy::PerRunSubdir`]
    /// path: the runner reaps only the dir it created itself (the vendor `CallerPrepared`
    /// path mints and owns its own dir).
    persist_runs: bool,
    /// The **ephemeral** per-service scratch base a `persist_runs false` keyless service
    /// mints its per-run `<run-id>/` under — the OS temp dir's
    /// `<temp>/afkd/runs/<service>` (the pre-ADR-0050 anchor), so an opted-out service's
    /// live scratch rides tmpfs and never lands on the persistent runs tree at all. Set
    /// by the wiring via [`Self::with_ephemeral_scratch_root`] only for a `persist_runs
    /// false` keyless service; `None` (the default, and every `persist_runs true` or
    /// `CallerPrepared` service) ⇒ mint under `base.scratch_dir` as today. Read on the
    /// [`ScratchPolicy::PerRunSubdir`] arm of [`Self::context_for`], and — being `Some`
    /// — is also what makes [`Self::reap_run_dir`] *relocate* a faulted run onto the
    /// persistent tree rather than leave it in volatile temp.
    ephemeral_scratch_root: Option<PathBuf>,
    /// The named confinement policies a sandbox scope resolves against (ADR-0015 §2).
    /// Assembled **key-blind** by the wiring (each entry pairs a top-level `sandbox`
    /// name with its opaque [`SandboxPolicy`]); the interpreter looks a name up here
    /// and pushes the attachment onto the run's confinement stack for the body's
    /// dynamic extent. There is no per-service sandbox seed on the base context
    /// (ADR-0015 §3): confinement is applied only by a body's own service sandbox
    /// ([`Body::confined`]) or a `with sandbox(s)` scope in its code.
    sandboxes: Vec<(String, SandboxPolicy)>,
    /// The **resolved** service-level environment baseline (ADR-0023): the `env`
    /// block's literal bindings, computed once at construction. Merged onto every
    /// run's context in [`Self::context_for`] (after the scratch-policy match, so it
    /// reaches both the interval and the caller-prepared path), winning a
    /// clash with a wiring-injected base var. Empty for a service with no `env`.
    service_env: BTreeMap<String, String>,
    /// The skill-preparation config the interpreter resolves/stages/grants an
    /// agent's skills with (ADR-0017 §4/§8 Revision §2): the search roots and the
    /// `kind → staging-subdir` map, assembled once config-wide by the wiring and
    /// handed to every run's interpreter. Empty by default (no roots/kinds) ⇒
    /// skill staging is a no-op, so a config that names no skills is unaffected.
    skill_prep: SkillPrep,
    /// The process-wide lane registry `daemon.reset_capacity` reads a lane's declared
    /// capacity from (lang-v2 §11.3). Read **per run**, not snapshotted: the boot apply and
    /// every accepted reload write the declared lanes onto it, and a reload that only edits
    /// a lane's capacity leaves a running service's runner in place. Empty by default, so a
    /// runner built without it (the `validate`/`doctor` build, tests) declares no lane.
    queues: Arc<QueueRegistry>,
    /// The seam a plugin action no trigger child serves runs through, one child per call
    /// (lang-v2 §16.3). Injected by the wiring, which is where the plugins root and the
    /// manifests are known; the default [`NoPluginCalls`] faults every call, so a runner
    /// built without it never silently succeeds a call it could not have made.
    plugin_calls: Arc<dyn PluginCalls + Send + Sync>,
    /// The per-run captured-output payload stamped onto every run's context
    /// (ADR-0027): the service's capturing sink plus its rendered `[name]` prefix, so a
    /// `run_agent` worker streams its child stdout/stderr into the same scrollback the
    /// `run_cmd` path uses. `None` headless (the worker drains its pipes as before). Held
    /// here — not on the base context — because [`Self::context_for`] rebuilds a fresh
    /// context for the `PerRunSubdir` policy and would otherwise drop a base-stamped
    /// value (the same reason `report`/`stop` are carried forward).
    worker_capture: Option<afkd_engine::log::CapturedOutput>,
    /// The per-run **narration** channel stamped onto every run's context (the
    /// service-log overhaul): the service's stamped sink plus its rendered `[name]`
    /// prefix, through which the interpreter frames its tagged step start/result
    /// lines. Built **unconditionally** (both modes — the stamped sink reaches the
    /// console headless and the scrollback interactive), so narration appears on both
    /// surfaces. Held here — not on the base context — for the same `PerRunSubdir`
    /// rebuild reason as `worker_capture`. Also handed to the worktree adapter (so its
    /// real git commands narrate through the one channel) by [`Self::with_narration`].
    narration: Option<afkd_engine::log::CapturedOutput>,
    /// The civil-time clock the keyless `PerRunSubdir` run ids are minted against
    /// (ADR-0050 §5): the same [`SystemLogClock`] the wiring stamps logs with, shared
    /// so a run's dir name and its log stamps read the same instant. Defaults to a
    /// fresh [`SystemLogClock`] so the many test call-sites need no new argument; the
    /// wiring re-points it via [`Self::with_naming_clock`] to share the composition
    /// root's clock.
    naming_clock: Arc<dyn LogClock>,
    /// The per-service file-log tee (ADR-0050 §3/§4) the keyless path installs its
    /// per-run `run.log` into for the duration of each run. `Some` on the run path,
    /// injected by the wiring via [`Self::with_run_log`]; `None` on the
    /// `validate`/`doctor` build (no file log) and in the many tests that omit it.
    run_log: Option<Arc<RunFileTee>>,
    /// The per-service JSONL trace sink (ADR-0068) the keyless path arms with each run's
    /// `trace.jsonl` file target, beside `run_log` and under the same gate. `Some` on the
    /// run path (the wiring passes the same sink the service's
    /// [`afkd_engine::trace::TraceHandle`] forwards to, via [`Self::with_trace_sink`]);
    /// `None` on the `validate`/`doctor` build and in the tests that omit it. The runner
    /// also writes each run's own beginning and end records on it (see [`Self::interpret`]).
    trace_sink: Option<Arc<JsonlTraceSink>>,
    /// The shared service → active-run-token registry the supervisor's Force arm reads
    /// to SIGKILL a wedged service's in-flight child group (ADR-0026). `Some` on the run
    /// path — the wiring hands every runner the **same** `Arc` the Supervisor reads
    /// (minted by `build_first`), so a run registers its token here for the run's extent
    /// via [`Self::install_active_run`]. `None` on the `validate`/`doctor` build and in
    /// every test that omits it (no Supervisor, so registration would be inert): the
    /// registration is then a no-op, leaving behaviour and all `ServiceRunner::new` call
    /// sites unchanged.
    active_runs: Option<Arc<ActiveRuns>>,
}

impl ServiceRunner {
    /// Build a runner for one service, obtaining each run's scratch dir per `scratch`
    /// (the keyless triggers use [`ScratchPolicy::PerRunSubdir`], the plugin trigger
    /// [`ScratchPolicy::CallerPrepared`]).
    ///
    /// `repo` is the service's working location (the worktree base); `worker` is
    /// a shared `Arc` so production injects one vendor-blind worker router across
    /// every service (ADR-0006 §6) while tests inject a mock. The command runner,
    /// filesystem, and worktree adapters are built over the shared `process_groups`,
    /// which is also retained as the interpreter's process-group seam. `prefix` is the
    /// human-readable `[name]` label stamped on the service's command output.
    pub fn new(
        worker: Arc<dyn Worker + Send + Sync>,
        process_groups: Arc<ChildProcessGroups>,
        repo: impl Into<PathBuf>,
        def: ServiceDef,
        scratch: ScratchPolicy,
        prefix: LinePrefix,
    ) -> Self {
        let repo = repo.into();
        let ServiceDef {
            on_trigger,
            workflows,
            agents,
            env,
        } = def;
        // Resolve the service `env` baseline once into its literal values (ADR-0023): each
        // binding's value verbatim, a later binding winning a name clash (intra-block
        // duplicates are already a load-time fault).
        let service_env = env.into_iter().map(|b| (b.name, b.value)).collect();
        Self {
            worker,
            commands: ShellCommandRunner::new(Arc::clone(&process_groups), prefix),
            fs: RealFileSystem,
            worktrees: GitWorktrees::new(repo, Arc::clone(&process_groups)),
            process_groups,
            clock: SystemClock,
            unix_clock: SystemWallClock,
            workflows,
            agents,
            on_trigger,
            scratch,
            // Absent ⇒ keep every run, byte-for-byte today's behaviour; the wiring flips
            // it via `with_persist_runs` for a service that opted out.
            persist_runs: true,
            // Absent ⇒ mint every run under the base's (persistent) scratch dir, as today.
            ephemeral_scratch_root: None,
            sandboxes: Vec::new(),
            service_env,
            skill_prep: SkillPrep::default(),
            queues: QueueRegistry::new(),
            plugin_calls: Arc::new(NoPluginCalls),
            worker_capture: None,
            narration: None,
            naming_clock: Arc::new(SystemLogClock::new()),
            run_log: None,
            trace_sink: None,
            active_runs: None,
        }
    }

    /// Set the named confinement policies a sandbox scope resolves against
    /// (ADR-0015 §2). Assembled key-blind by the wiring; left empty when the
    /// config defines no `sandbox`. The base context is always unsandboxed — a
    /// policy is applied only by a sandbox scope around or inside a body's code.
    pub fn with_sandboxes(mut self, sandboxes: Vec<(String, SandboxPolicy)>) -> Self {
        self.sandboxes = sandboxes;
        self
    }

    /// Set the skill-preparation config the interpreter uses to resolve, stage, and
    /// grant an agent's skills (ADR-0017 §4/§8 Revision §2). Assembled once
    /// config-wide by the wiring (the search roots + the `kind → staging-subdir`
    /// map); left empty (no roots/kinds) when nothing names a skill, in which case
    /// skill staging is a no-op.
    pub fn with_skill_prep(mut self, skill_prep: SkillPrep) -> Self {
        self.skill_prep = skill_prep;
        self
    }

    /// Set the lane registry `daemon.reset_capacity` restores a declared capacity from
    /// (lang-v2 §11.3). The wiring passes the process-wide registry, and each run reads the
    /// lanes it last applied; left empty otherwise, where every lane reads as undeclared.
    pub fn with_queues(mut self, queues: Arc<QueueRegistry>) -> Self {
        self.queues = queues;
        self
    }

    /// Set the seam a plugin action outside its service's own trigger child runs through
    /// (lang-v2 §16.3). Injected by the wiring, which knows the installed plugins; left as
    /// the faulting default otherwise.
    pub fn with_plugin_calls(mut self, plugin_calls: Arc<dyn PluginCalls + Send + Sync>) -> Self {
        self.plugin_calls = plugin_calls;
        self
    }

    /// Set whether a **successful** keyless run keeps its per-run scratch dir (the
    /// `persist_runs` service key). The default (unset ⇒ `true`) persists every run as
    /// today; passing `false` makes [`Self::run_once_facts`] delete a successful run's
    /// own `<run-id>/` dir at teardown while keeping a **faulted** one. The wiring passes
    /// `service.persist_runs` here.
    pub fn with_persist_runs(mut self, persist_runs: bool) -> Self {
        self.persist_runs = persist_runs;
        self
    }

    /// Point a `persist_runs false` keyless service's per-run scratch at the **ephemeral**
    /// base `root` (`<temp>/afkd/runs/<service>`) instead of the persistent runs tree, so
    /// the live scratch never lands under the central `<state dir>/runs/` at all. The wiring passes
    /// `Some` only for a `persist_runs false` service on the keyless path; `None` (the
    /// default) leaves every mint on `base.scratch_dir`, byte-for-byte today's behaviour.
    /// A faulted run is then relocated from here onto the persistent tree by
    /// [`Self::reap_run_dir`], so a failure stays debuggable where a human looks for it.
    pub fn with_ephemeral_scratch_root(mut self, root: Option<PathBuf>) -> Self {
        self.ephemeral_scratch_root = root;
        self
    }

    /// Route this service's `run_cmd` output through `sink` instead of the default
    /// console [`StdioSink`](afkd_engine::log::StdioSink) (ADR-0027): the
    /// interactive front-end installs a capturing sink so a child's stdout/stderr is
    /// retained for the per-service log view and never reaches the alternate-screen
    /// terminal. The headless `run` path leaves this unset, so output goes to the console.
    pub fn with_sink(mut self, sink: Arc<dyn afkd_engine::log::LogSink>) -> Self {
        self.commands = self.commands.with_sink(sink);
        self
    }

    /// Divert this service's **verbatim** `run_cmd` child output through `sink`, leaving
    /// the runner's `[RUN]`/`[OK]` narration on the `with_sink` sink (ADR-0059 firehose
    /// split). The daemon wiring passes a file-only sink onto this run's `run.log`, so the
    /// child firehose stays out of the journal while narration keeps riding stdout. Left
    /// unset elsewhere, so child output follows the `with_sink` sink unchanged.
    pub fn with_output_sink(mut self, sink: Arc<dyn afkd_engine::log::LogSink>) -> Self {
        self.commands = self.commands.with_output_sink(sink);
        self
    }

    /// Set the per-run captured-output payload stamped onto every run's context so a
    /// `run_agent` worker streams its child stdout/stderr into the service's scrollback
    /// (ADR-0027) — the `run_agent` sibling of [`Self::with_sink`]. Left `None` headless,
    /// where the worker drains its pipes byte-for-byte as before. The interactive
    /// front-end passes the same `Arc` sink it hands `with_sink`, so an agent's output
    /// and a `run_cmd`'s output share one ring.
    pub fn with_worker_capture(
        mut self,
        capture: Option<afkd_engine::log::CapturedOutput>,
    ) -> Self {
        self.worker_capture = capture;
        self
    }

    /// Set the per-run narration channel (the service-log overhaul): stored for
    /// [`Self::context_for`] to stamp onto every run's context **and** handed to the
    /// worktree adapter, so the interpreter's tagged step lines and the adapter's
    /// real git-command lines ride the one shared channel.
    pub fn with_narration(mut self, narration: Option<afkd_engine::log::CapturedOutput>) -> Self {
        self.worktrees = self.worktrees.with_narration(narration.clone());
        self.narration = narration;
        self
    }

    /// Qualify this service's worktree branch and dir with its own name, so two
    /// services sharing a `work_dir` and running on the same second — thus minting the
    /// SAME run token, since `RunKind::Interval`/`Manual` are not service-qualified —
    /// can never mint the same branch/dir and reset or remove each other's live
    /// checkout. The default (unset ⇒ `None`) keeps the un-namespaced
    /// `afkd/run/<token>` shape; the production wiring passes `&service.name` here,
    /// mirroring [`Self::with_narration`]. Uniqueness lives in the `<service>/<token>`
    /// pair, matching the per-service scratch root and the lifecycle token precedent.
    /// The service's identity is folded into its branch segment on the way in
    /// (`afkd_lang::name_segment`, see `GitWorktrees::set_namespace`), so the caller
    /// hands over the service's real name.
    pub fn with_worktree_namespace(mut self, name: impl Into<String>) -> Self {
        self.worktrees.set_namespace(Some(name.into()));
        self
    }

    /// Set the civil-time clock the keyless `PerRunSubdir` run ids are minted
    /// against (ADR-0050 §5). The wiring passes the SAME shared [`SystemLogClock`] it
    /// stamps logs with, so a run's dir name and its log stamps read the one instant;
    /// tests inject a fixed clock for a deterministic name. Left the default fresh
    /// [`SystemLogClock`] unless set.
    pub fn with_naming_clock(mut self, clock: Arc<dyn LogClock>) -> Self {
        self.naming_clock = clock;
        self
    }

    /// Set the per-service file-log tee (ADR-0050 §3/§4) the keyless path installs each
    /// run's `run.log` into. The run wiring passes the same tee that **is** the
    /// service's sink; left `None` (no file log) on the `validate`/`doctor` build.
    pub fn with_run_log(mut self, run_log: Option<Arc<RunFileTee>>) -> Self {
        self.run_log = run_log;
        self
    }

    /// Set the per-service JSONL trace sink (ADR-0068) the keyless path arms with each
    /// run's `trace.jsonl` target, beside [`Self::with_run_log`] and under the same
    /// gate. The run wiring passes the same sink the service's
    /// [`afkd_engine::trace::TraceHandle`] forwards to (so the interpreter's node events
    /// reach the file it opens); left `None` (no trace file) on the `validate`/`doctor`
    /// build.
    pub fn with_trace_sink(mut self, trace_sink: Option<Arc<JsonlTraceSink>>) -> Self {
        self.trace_sink = trace_sink;
        self
    }

    /// Set the shared service → active-run-token registry a run registers its run token
    /// into for the run's extent (ADR-0026), so the supervisor's Force arm can resolve
    /// and SIGKILL a wedged service's in-flight child group. The run wiring passes the
    /// **same** `Arc` it hands the Supervisor (minted by `build_first`); left `None` on the
    /// `validate`/`doctor` build and in tests, where registration is a no-op.
    pub fn with_active_runs(mut self, active_runs: Arc<ActiveRuns>) -> Self {
        self.active_runs = Some(active_runs);
        self
    }

    /// Derive the per-run context for one run from `base`, per the policy.
    ///
    /// # Errors
    ///
    /// A message naming the variable when the service's `work_dir` or an `env` value
    /// references a run-injected var (`@{env:AFKD_SCRATCH_DIR}`, …) with no value in
    /// this run's environment. The run faults before a single step runs — a
    /// reference that validated at load is never used as its own literal text.
    fn context_for(&self, base: &RunContext) -> Result<RunContext, String> {
        let mut ctx = match &self.scratch {
            ScratchPolicy::PerRunSubdir { manual } => {
                // Mint the run id from the §5 grammar: the keyless case (no kind/id/
                // attempt), or `-m` in the attempt slot for the manual `t` trigger. The
                // same-second conflict rule stats the natural name under the resolved
                // scratch root and inserts `-<ms>` only on a real collision (uniqueness
                // now comes from the timestamp + this rule, not a monotonic counter).
                let kind = if *manual {
                    RunKind::Manual
                } else {
                    RunKind::Interval
                };
                // A `persist_runs false` service mints under the ephemeral temp base
                // instead of the base context's persistent one — resolved once, so the
                // collision probe and the join can never disagree about the base.
                let scratch_base = self
                    .ephemeral_scratch_root
                    .as_deref()
                    .unwrap_or(&base.scratch_dir);
                let name = run_id(self.naming_clock.now_local(), &kind, |candidate| {
                    scratch_base.join(candidate).exists()
                });
                let token = RunToken::new(name);
                let scratch = scratch_base.join(token.as_str());
                // The one effect this layer adds: make the per-run scratch area
                // exist before the steps (and the agent) reference it.
                // Best-effort: a failure surfaces later as a missing-file fault
                // in a step, not a panic here.
                let _ = self.fs.create_dir_all(&scratch);
                let mut ctx = RunContext::new(base.working_dir.clone(), scratch, token);
                ctx.extra_env = base.extra_env.clone();
                // The base context is unsandboxed (ADR-0015 §3): a policy is applied
                // only by an `in_sandbox` scope the interpreter pushes per body.
                // Carry the run's cooperative stop forward from the base the
                // trigger stamped it onto (ADR-0009 §8), so the per-run context
                // the interpreter sees can observe a graceful-shutdown flip.
                ctx.stop = base.stop.clone();
                // Carry the run's observer handle forward, exactly as the stop is
                // (ADR-0024 §2f): this arm builds a FRESH RunContext, so without
                // this the supervisor's ReportingRunner-stamped handle would be
                // reset to the no-op default here — silently dropping every
                // breadcrumb for the interval/daily/hourly/fswatch triggers.
                ctx.report = base.report.clone();
                // Carry the run's trace observer handle forward for the SAME reason as
                // `report` above (ADR-0068 / ADR-0050 §3): this arm mints a FRESH
                // RunContext, so without this the ReportingRunner-stamped per-service
                // handle is reset to the no-op default here, silently dropping every
                // trace node — and so `trace.jsonl` is never written — for the
                // interval/daily/hourly/fswatch/monthly and manual `t` triggers.
                ctx.trace.clone_from(&base.trace);
                // Carry the write-side control handle and the service's identity
                // forward for the same reason (ADR-0052 §5/§6): without them a
                // lifecycle step under an interval/daily/hourly/fswatch trigger would
                // hold the detached `ControlHandle::noop` and an unresolvable `self`,
                // so `afkd_stop`/`afkd_trigger`/… would silently reach nothing.
                ctx.control = base.control.clone();
                ctx.service.clone_from(&base.service);
                // Carry what the trigger passes its run slots (lang-v2 §12.6) for the
                // same reason: without it an fswatch run's `changes` and a webhook run's
                // `request` would never reach the slot that names them.
                ctx.payload.clone_from(&base.payload);
                ctx
            }
            // The trigger already prepared (and populated) the scratch directory;
            // its context is used verbatim (unsandboxed at the base, ADR-0015 §3).
            ScratchPolicy::CallerPrepared => base.clone(),
        };
        // Merge the resolved service `env` baseline AFTER the match (ADR-0023, B1):
        // both scratch policies route through here, so applying it post-match reaches
        // the interval path AND the caller-prepared path — the exact services
        // carrying the wiring-injected creds this feature composes with. The baseline
        // wins a clash with the wiring-injected base var (deliberate shadowing, Q3);
        // an enclosing `in_env` later wins over it (applied by the interpreter).
        for (name, value) in &self.service_env {
            ctx.extra_env.insert(name.clone(), value.clone());
        }
        // Advertise the per-run scratch dir to every child, for EVERY trigger kind
        // (ADR-0050 §5): a post-match insert reaches the `PerRunSubdir` rebuild
        // (interval/daily/hourly/monthly/fswatch/manual `t`) AND the `CallerPrepared`
        // vendor path — the value is `ctx.scratch_dir` on both. Deliberately AFTER the
        // service-`env` loop so afkd's real scratch path is AUTHORITATIVE: a user's
        // `env { AFKD_SCRATCH_DIR "…" }` cannot repoint the agent at a directory afkd
        // never created. Vendor triggers used to each insert this themselves; that is
        // now dead weight — this one seam serves them all.
        ctx.extra_env.insert(
            ENV_SCRATCH_DIR.to_string(),
            ctx.scratch_dir.to_string_lossy().into_owned(),
        );
        // Stamp the per-run captured-output payload AFTER the scratch-policy match
        // (ADR-0027), so it reaches BOTH the `PerRunSubdir` rebuild — which mints a
        // fresh `RunContext` that would otherwise drop a base-stamped field — and the
        // `CallerPrepared` path. This is what lets a `run_agent` worker stream
        // its child output into the service's scrollback. `None` headless.
        ctx.captured_output.clone_from(&self.worker_capture);
        // Stamp the per-run narration channel the SAME way and for the SAME
        // carry-forward reason (the service-log overhaul): it must reach both scratch
        // policies and survive the `PerRunSubdir` rebuild, so the interpreter's tagged
        // step lines land on every trigger, not just the caller-prepared one.
        ctx.narration.clone_from(&self.narration);
        // Late-bind the `@{run:KEY}` context references the config const pass left
        // literal in the service `env` baseline — the context-level half of the rule the
        // interpreter applies to a step's operands. Bound against the run's context map
        // (`scratch_dir`/`name`), built from `ctx.scratch_dir` alone: a user's
        // `env { AFKD_SCRATCH_DIR "…" }` binding therefore cannot repoint `@{run:…}`.
        let context = ctx.run_context_map();
        for value in ctx.extra_env.values_mut() {
            if afkd_lang::has_context_ref(value) {
                *value = afkd_lang::bind_run_context(value, &context)?;
            }
        }
        // …and the same for `work_dir`, which is both the spawn cwd and the anchor every
        // relative step path resolves against, so a literal here would misdirect the
        // whole run rather than one step.
        let raw_working_dir = ctx.working_dir.to_string_lossy().into_owned();
        if afkd_lang::has_context_ref(&raw_working_dir) {
            ctx.working_dir =
                PathBuf::from(afkd_lang::bind_run_context(&raw_working_dir, &context)?);
        }
        Ok(ctx)
    }

    /// Open this run's `run.log` and arm its `trace.jsonl` inside its scratch dir for the
    /// run's extent (ADR-0050 §3/§4, ADR-0068), returning the guard that clears both on
    /// drop. Only the keyless `PerRunSubdir` path opens here (the vendor `CallerPrepared`
    /// triggers own the open/close at their own dir-mint seam); either leg is a no-op when
    /// its sink is unwired (the `validate`/`doctor` build) or the file cannot be created.
    /// The files live *inside* the run dir (`<base scratch>/<name>/`), which
    /// [`Self::context_for`] has already minted: one run, one directory.
    fn run_files(&self, ctx: &RunContext) -> Option<RunFileLog<'_>> {
        if !matches!(self.scratch, ScratchPolicy::PerRunSubdir { .. }) {
            return None;
        }
        let dir = ctx.scratch_dir.clone();
        Some(RunFileLog::open(
            self.run_log.as_ref(),
            self.trace_sink.as_ref(),
            move |file| {
                std::fs::File::create(dir.join(file))
                    .ok()
                    .map(|f| Box::new(f) as Box<dyn Write + Send>)
            },
        ))
    }

    /// Interpret `body` under `ctx`, bracketed by the run's own records on the trace sink
    /// (ADR-0068): [`JsonlTraceSink::run_began`] before the body, and
    /// [`JsonlTraceSink::run_ended`] with its outcome and wall time once it returns,
    /// whatever the outcome — so `afkd runs` can tell a run between two top-level steps
    /// (every root closed) from one that has ended. They are written here, inside the
    /// caller's armed window, because this is where the file is armed for the keyless
    /// runs and the vendor `CallerPrepared` attempts alike (those arm the same sink before
    /// calling in); on an idle sink both are no-ops. The outcome maps as
    /// `ReportingRunner` maps a run (`Proceed`/`Break` ok, `Fault` failed), so the
    /// recorded verdict and the live run counters agree.
    fn interpret(&self, body: &Body, ctx: &RunContext) -> RunFacts {
        let sink = self.trace_sink.as_deref();
        if let Some(sink) = sink {
            sink.run_began();
        }
        let started = self.clock.now();
        let declared = self.queues.declared();
        let facts = Interpreter::new(
            &*self.worker,
            &self.commands,
            &self.fs,
            &self.worktrees,
            &self.workflows,
            &self.agents,
            self.process_groups.as_ref(),
            &self.clock,
            &self.unix_clock,
            &self.sandboxes,
            &self.skill_prep,
        )
        .with_queues(&declared)
        .with_plugin_calls(&*self.plugin_calls)
        .run(body, ctx);
        if let Some(sink) = sink {
            let elapsed = self.clock.now().saturating_duration_since(started);
            sink.run_ended(
                matches!(facts.outcome, Signal::Proceed | Signal::Break),
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            );
        }
        facts
    }

    /// Register this run's `(service, run_token)` in the shared [`ActiveRuns`] registry
    /// for the run's extent (ADR-0026), returning a guard that deregisters on drop — the
    /// `active_runs` sibling of [`Self::run_files`], and the
    /// link that lets the supervisor's Force arm find and SIGKILL a wedged service's
    /// in-flight child group. `None` (no registration) when no registry is wired (the
    /// `validate`/`doctor` build, every test) or `ctx.service` is absent (no service to
    /// key on — a bare `run_workflow`/`load`); the token registered is `ctx.run_token`,
    /// the **same** one the child's process group is tracked under. The guard's `Drop`
    /// clears the entry on a normal/faulting/panicking run — but a *wedge* never drops
    /// it, so the token stays registered and Force can still reach the live group.
    fn install_active_run(&self, ctx: &RunContext) -> Option<ActiveRunGuard<'_>> {
        let active_runs = self.active_runs.as_ref()?;
        let service = ctx.service.as_ref()?;
        active_runs.register(service, ctx.run_token.as_str());
        Some(ActiveRunGuard {
            active_runs,
            service: service.clone(),
            token: ctx.run_token.as_str().to_string(),
        })
    }

    /// Dispose of a `persist_runs false` service's run dir at run end — the symmetric
    /// bookend to the `create_dir_all` in [`Self::context_for`]. A no-op unless the
    /// service opted out (`!persist_runs`) and this is the keyless
    /// [`ScratchPolicy::PerRunSubdir`] path (so `run_dir` is the `<run-id>/` subdir the
    /// runner itself minted — never the vendor's `CallerPrepared` dir: a plugin trigger's
    /// `init`/`cleanup` runs in the base context, and reaping that would delete the
    /// service's whole runs root). Applies to every body the runner executes — an
    /// `on_trigger` run and an `init`/`cleanup` lifecycle body alike.
    ///
    /// The disposal itself is [`dispose_run_dir`], the one a plugin trigger's attempts go
    /// through too: a [`Signal::Proceed`]/[`Signal::Break`] run is clean and deleted; a
    /// faulted one is kept, and with an
    /// [`ephemeral_scratch_root`](Self::with_ephemeral_scratch_root) — the dir is sitting
    /// in volatile temp — moved onto `persistent_root` (the service's `runs_base` dir —
    /// `runs_dir` when configured, else `<state dir>/runs/<service>`) as
    /// `<persistent_root>/<run-id>`. With no ephemeral base (every unit-test runner) the dir
    /// is already on the persistent tree and is simply kept in place.
    ///
    /// Called after the inner guard scope dropped the `run.log`/`trace.jsonl` handles, so
    /// both transcripts are complete before they are copied or removed.
    fn reap_run_dir(&self, outcome: &Signal, run_dir: &Path, persistent_root: &Path) {
        if self.persist_runs || !matches!(self.scratch, ScratchPolicy::PerRunSubdir { .. }) {
            return;
        }
        dispose_run_dir(
            run_dir,
            self.ephemeral_scratch_root
                .as_ref()
                .map(|_| persistent_root),
            matches!(outcome, Signal::Proceed | Signal::Break),
        );
    }
}

/// Deregisters this run's `(service, token)` from the shared [`ActiveRuns`] registry
/// when dropped, so a run's token is cleared at run end even on an early return or panic
/// (ADR-0026) — the `active_runs` sibling of [`RunFileLog`]. A *wedged* run
/// never reaches its drop, deliberately leaving the token registered so Force can find
/// the live child group to kill.
struct ActiveRunGuard<'a> {
    active_runs: &'a ActiveRuns,
    service: String,
    token: String,
}

impl Drop for ActiveRunGuard<'_> {
    fn drop(&mut self) {
        self.active_runs.deregister(&self.service, &self.token);
    }
}

impl StepsRunner for ServiceRunner {
    fn run_once(&self, base: &RunContext) -> Signal {
        // The per-run entry is the fact-collecting entry with the aggregate
        // dropped: one interpreter, one context construction, the same
        // `on_trigger` body.
        self.run_once_facts(base).outcome
    }

    fn run_once_facts(&self, base: &RunContext) -> RunFacts {
        // `duration` stays ZERO here — the ReportingRunner wrapping this runner stamps the
        // authoritative run span (ADR-0024).
        self.run_in(base, &self.on_trigger)
    }

    fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
        // Nothing to run ⇒ no run. Minting a §5 run dir and creating its `run.log` for
        // a body with no code leaves a record of nothing that outnumbers the real runs
        // (ADR-0050 §3): every arm and every stop of a service declaring no `init`/
        // `cleanup` left one such dir each. `Proceed` is exactly what interpreting an
        // empty body already returned, so ADR-0012 §5 (an empty `init` is success and
        // gates nothing) is unchanged — this is observationally inert above the seam.
        if body.is_empty() {
            return Signal::Proceed;
        }
        self.run_in(base, body).outcome
    }
}

impl ServiceRunner {
    /// Run `body` once from `base` — the one path an `on_trigger` run and an `init`/
    /// `cleanup` body share: derive the per-run context (same scratch policy, run-token
    /// minting, and sandbox registry, so a lifecycle spawn is confined identically to an
    /// `on_trigger` spawn — ADR-0015 §2/§3), open the run's files and register its token
    /// for the body's extent, interpret, and dispose of the run dir. The run's
    /// already-computed cost/turns/tokens ride out beside the terminal signal.
    fn run_in(&self, base: &RunContext, body: &Body) -> RunFacts {
        let ctx = match self.context_for(base) {
            Ok(ctx) => ctx,
            // An unresolvable run-injected ref in `work_dir` / an `env` value: fault the
            // whole run with the diagnostic, before any step runs.
            Err(msg) => return RunFacts::of(Signal::Fault(msg)),
        };
        // The dir this run minted (`context_for` created it on the `PerRunSubdir` path):
        // captured before the guard block so `reap_run_dir` can delete (or, faulted and
        // ephemeral, relocate) it once the run ends, symmetric to that create.
        let run_dir = ctx.scratch_dir.clone();
        // Interpret inside an inner scope so the `run.log`/`trace.jsonl`/active-run guards
        // drop — closing those files — BEFORE any `persist_runs false` reap removes the
        // dir out from under them.
        let facts = {
            let _run_files = self.run_files(&ctx);
            // Register this run's run token so a Force on a wedged stop can resolve and
            // SIGKILL its child group (ADR-0026); the guard deregisters on the way out, but a
            // wedge never drops it — leaving the token for Force, by design.
            let _active_run = self.install_active_run(&ctx);
            self.interpret(body, &ctx)
        };
        // Stamp the run's own identity: the last component of the dir this run used
        // IS the §5 run id, on both scratch policies (`PerRunSubdir` minted it just
        // above; `CallerPrepared` was handed the vendor's `<root>/<name>`). Read back
        // rather than recomputed, so the same-second `-<ms>` collision rule is never
        // applied twice and `@{run:name}` cannot disagree with the directory on disk.
        let facts = match run_dir.file_name().and_then(|name| name.to_str()) {
            Some(name) => facts.with_run_id(name),
            // A scratch dir with no final component (`/`, `..`): leave it unstamped
            // rather than invent a name.
            None => facts,
        };
        self.reap_run_dir(&facts.outcome, &run_dir, &base.scratch_dir);
        facts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::log::{RUN_LOG_FILE, TRACE_FILE};
    use afkd_engine::testutil::{
        call_stmt, code_body, send_stmt, shell_body, shell_stmt, worktree_stmt, RecordingWorker,
    };
    use afkd_engine::worker::RunOutcome;
    use afkd_lang::SettingsTree;
    use std::time::Duration;
    use tempfile::TempDir;

    fn base_in(dir: &TempDir) -> RunContext {
        RunContext::new(
            dir.path(),
            dir.path().join("scratch"),
            RunToken::new("base"),
        )
    }

    fn agent(name: &str) -> Agent {
        Agent {
            name: name.into(),
            namespace: String::new(),
            line: 1,
            worker_kind: "test-worker".into(),
            timeout: Duration::from_secs(3600),
            skills: Vec::new(),
            settings: SettingsTree::default(),
            plugin_settings: Vec::new(),
        }
    }

    /// A [`LogClock`] pinned to a fixed instant, so the §5 run id is deterministic.
    struct FixedClock(afkd_engine::logclock::StampTime);
    impl LogClock for FixedClock {
        fn now_local(&self) -> afkd_engine::logclock::StampTime {
            self.0
        }
    }

    /// The shared naming clock the runner tests inject: 2026-06-26 17:42:09.123.
    fn fixed_clock() -> Arc<dyn LogClock> {
        Arc::new(FixedClock(afkd_engine::logclock::StampTime {
            year: 2026,
            month: 6,
            day: 26,
            hour: 17,
            minute: 42,
            second: 9,
            millis: 123,
        }))
    }

    /// The keyless run id [`fixed_clock`] yields (`<yymmdd>-<hhmmss>`), and the name a
    /// same-second collision falls back to (`…-<ms>`).
    const FIXED_NAME: &str = "260626-174209";
    const FIXED_NAME_MS: &str = "260626-174209-123";

    // ---- `@{run:name}`: the run stamps the run dir it actually used (ADR-0064) ----

    /// The service root's entries, sorted — one reading of what the runs wrote, so a
    /// `run_id` assertion can be compared against the directories themselves rather
    /// than against a second hand-written literal.
    fn run_dirs_in(root: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(root)
            .expect("the service root holds this run's run dir")
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Two consecutive `PerRunSubdir` runs each stamp the run dir they
    /// actually wrote. The second mint hits the first's name under the fixed clock, so
    /// §5's same-second rule inserts `-<ms>` — and the stamped fact must be *that* name,
    /// not the natural pre-collision one. Both facts are checked against the directories
    /// read back off disk (one fixture, two readings of the same datum), so a
    /// regression that recomputed the name instead of reading it fails here.
    #[test]
    fn two_runs_stamp_the_two_run_dirs_they_actually_wrote() {
        let dir = TempDir::new().unwrap();
        let runner = reaping_runner(&dir, shell_body("true"));
        let base = base_in(&dir);

        let first = runner.run_once_facts(&base).run_id;
        let second = runner.run_once_facts(&base).run_id;

        assert_ne!(first, second, "two runs of one service name two runs");
        let on_disk = run_dirs_in(&dir.path().join("scratch"));
        assert_eq!(
            vec![first.clone().expect("first run stamped a name")],
            on_disk[..1].to_vec(),
        );
        assert_eq!(
            vec![second.clone().expect("second run stamped a name")],
            on_disk[1..].to_vec(),
        );
        // And the collision arm is the one that ran: the second name carries the `-<ms>`.
        assert_eq!(first.as_deref(), Some(FIXED_NAME));
        assert_eq!(second.as_deref(), Some(FIXED_NAME_MS));
    }

    /// The `CallerPrepared` mirror — the vendor trigger minted the run id and
    /// the directory, attempt component included (§5), and the run reads that dir
    /// verbatim.
    #[test]
    fn a_caller_prepared_run_stamps_the_dir_the_vendor_prepared() {
        let dir = TempDir::new().unwrap();
        let runner = ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: shell_body("true"),
                workflows: Vec::new(),
                agents: Vec::new(),
                env: Vec::new(),
            },
            ScratchPolicy::CallerPrepared,
            LinePrefix::plain("selfdev"),
        );

        let stamped = |name: &str| {
            let scratch = dir.path().join(name);
            std::fs::create_dir_all(&scratch).unwrap();
            let ctx = RunContext::new(dir.path(), scratch, RunToken::new(name));
            runner.run_once_facts(&ctx).run_id
        };

        assert_eq!(
            stamped("260722-141802-card-IZBI0GeQ-2").as_deref(),
            Some("260722-141802-card-IZBI0GeQ-2")
        );
    }

    // ---- `persist_runs` run-dir reaping (the create-then-delete-on-success seam) ----

    /// Build a keyless `PerRunSubdir` runner over `body` with the fixed naming clock, so
    /// its one run lands under `scratch/<FIXED_NAME>` — the shared scaffold for the
    /// `persist_runs` reaping tests below.
    fn reaping_runner(dir: &TempDir, body: Body) -> ServiceRunner {
        ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: body,
                workflows: Vec::new(),
                agents: Vec::new(),
                env: Vec::new(),
            },
            ScratchPolicy::PerRunSubdir { manual: false },
            LinePrefix::plain("probe"),
        )
        .with_naming_clock(fixed_clock())
    }

    #[test]
    fn persist_runs_keeps_or_reaps_the_run_dir() {
        // Where each run's dir ends up, by `persist_runs` (unset is `true`), the
        // ephemeral base (`<dir>/tmp`, standing in for `<temp>/afkd/runs/<service>`), the
        // entry (a run, or an `init`/`cleanup` body: the seam is body-agnostic) and how
        // the body ended. The body records the live `$AFKD_SCRATCH_DIR` inside itself —
        // which also proves it was a real writable path during the run.
        const PROOF: &str = r#"printf '%s' "$AFKD_SCRATCH_DIR" > "$AFKD_SCRATCH_DIR/proof""#;
        let live = |root: &str| format!("{root}/{FIXED_NAME}");
        // (label, persist_runs, ephemeral, a lifecycle body, it faults, where the kept
        // dir's run ran — `None` when the run dir is reaped).
        let cases = [
            (
                "the default keeps a run",
                None,
                false,
                false,
                false,
                Some(live("scratch")),
            ),
            (
                "an explicit true keeps an init",
                Some(true),
                false,
                true,
                false,
                Some(live("scratch")),
            ),
            // A successful opted-out run is deleted, and the now-empty service root
            // goes with it.
            ("false reaps a run", Some(false), false, false, false, None),
            (
                "false reaps a cleanup",
                Some(false),
                false,
                true,
                false,
                None,
            ),
            // A failure stays debuggable even for an opted-out service.
            (
                "false keeps a fault",
                Some(false),
                false,
                false,
                true,
                Some(live("scratch")),
            ),
            // An ephemeral run never so much as creates the persistent root.
            (
                "an ephemeral success",
                Some(false),
                true,
                false,
                false,
                None,
            ),
            // A faulted ephemeral run is relocated onto the persistent tree — left in
            // temp, a failure dies on the next reboot where nobody looks — after
            // running in temp.
            (
                "an ephemeral fault",
                Some(false),
                true,
                false,
                true,
                Some(live("tmp")),
            ),
        ];
        for (label, persist, ephemeral, lifecycle, faults, kept) in cases {
            let dir = TempDir::new().unwrap();
            let mut steps = vec![shell_stmt(PROOF)];
            if faults {
                steps.push(shell_stmt("false"));
            }
            let body = code_body(steps);
            let mut runner = reaping_runner(&dir, body.clone());
            if let Some(persist) = persist {
                runner = runner.with_persist_runs(persist);
            }
            if ephemeral {
                runner = runner.with_ephemeral_scratch_root(Some(dir.path().join("tmp")));
            }
            let base = base_in(&dir);
            let signal = match lifecycle {
                true => runner.run_body(&base, &body),
                false => runner.run_once(&base),
            };
            assert_eq!(
                matches!(signal, Signal::Fault(_)),
                faults,
                "{label}: {signal:?}"
            );
            match kept {
                Some(ran_in) => assert_eq!(
                    std::fs::read_to_string(dir.path().join(format!("scratch/{FIXED_NAME}/proof")))
                        .unwrap_or_else(|e| panic!("{label}: the run dir was not kept: {e}")),
                    dir.path().join(ran_in).display().to_string(),
                    "{label}"
                ),
                None => assert!(!dir.path().join("scratch").exists(), "{label}"),
            }
            assert!(
                !dir.path().join("tmp").exists(),
                "{label}: temp is left empty"
            );
        }
    }

    // ---- the same seam on the lifecycle path (`init`/`cleanup` via `run_body`) ----

    /// An **empty** lifecycle body mints no run at all: no run id, no dir, no
    /// `run.log`. A service declaring no `init`/`cleanup` is armed and stopped on every
    /// daemon start, cold reload and operator `Start`/`Stop`, and each of those calls
    /// left a dir behind holding a 0-byte `run.log` and nothing else. Asserting the
    /// service root itself is absent is what pins the guard *ahead* of `context_for`:
    /// a create-then-reap would leave the same end state for the run dir but would
    /// still have statted the same-second collision rule and opened the file.
    ///
    /// `persist_runs` is left at its default (keep), so nothing but the guard can
    /// explain the missing dir — an opted-out runner would reap it either way.
    #[test]
    fn an_empty_lifecycle_body_mints_no_run_dir() {
        let dir = TempDir::new().unwrap();
        let runner = reaping_runner(&dir, Body::default());
        assert_eq!(
            runner.run_body(&base_in(&dir), &Body::default()),
            Signal::Proceed
        );
        assert!(
            !dir.path().join(format!("scratch/{FIXED_NAME}")).exists(),
            "an empty lifecycle body mints no run dir",
        );
        assert!(
            !dir.path().join("scratch").exists(),
            "and the service root is never created either",
        );
    }

    // ---- the `persist_runs false` ephemeral base (live scratch in temp, faults relocated) ----

    /// A `persist_runs false` runner whose ephemeral base is `<dir>/tmp` (standing in for
    /// `<temp>/afkd/runs/<service>`), while `base_in`'s `<dir>/scratch` stays the
    /// **persistent** per-service root a fault relocates onto. The shared scaffold for the
    /// ephemeral tests below.
    fn ephemeral_runner(dir: &TempDir, body: Body) -> ServiceRunner {
        reaping_runner(dir, body)
            .with_persist_runs(false)
            .with_ephemeral_scratch_root(Some(dir.path().join("tmp")))
    }

    /// A faulted `init` run
    /// is relocated whole, `run.log` and `trace.jsonl` complete — which is what proves the
    /// guards closed *before* the copy. A relocation that ran before the tee closed fails
    /// here. A service that will not start is diagnosed from exactly these two files.
    #[test]
    fn a_faulted_ephemeral_lifecycle_run_relocates_its_transcripts() {
        use afkd_engine::log::{stdio_sink, RunFileTee};

        let dir = TempDir::new().unwrap();
        let tee = Arc::new(RunFileTee::new(fixed_clock(), stdio_sink()));
        let sink = Arc::clone(&tee) as Arc<dyn afkd_engine::log::LogSink>;
        let trace_sink = Arc::new(JsonlTraceSink::new());
        let runner = ephemeral_runner(&dir, Body::default())
            .with_sink(Arc::clone(&sink))
            .with_narration(Some(afkd_engine::log::CapturedOutput {
                sink: Arc::clone(&sink),
                prefix: Arc::from(&b"[probe] "[..]),
                node: None,
            }))
            .with_run_log(Some(Arc::clone(&tee)))
            .with_trace_sink(Some(Arc::clone(&trace_sink)));
        let handle = afkd_engine::trace::TraceHandle::new(
            Arc::clone(&trace_sink) as Arc<dyn afkd_engine::trace::TraceSink>,
            "probe",
            fixed_clock(),
        );
        let base = base_in(&dir).with_trace(handle);
        // An `init` that narrates, then fails to start.
        let body = code_body(vec![
            shell_stmt(r#"printf 'starting supervise.sh\n'"#),
            shell_stmt("false"),
        ]);
        assert!(
            matches!(runner.run_body(&base, &body), Signal::Fault(_)),
            "the nonzero run_cmd faults the lifecycle body",
        );

        let run_dir = dir.path().join(format!("scratch/{FIXED_NAME}"));
        assert!(
            run_dir.is_dir(),
            "a faulted ephemeral lifecycle run dir is relocated onto the persistent tree",
        );
        let log = std::fs::read_to_string(run_dir.join(RUN_LOG_FILE)).unwrap();
        assert!(
            log.contains("starting supervise.sh"),
            "the relocated `run.log` holds the body's narration in full: {log:?}",
        );
        let trace = std::fs::read_to_string(run_dir.join(TRACE_FILE)).unwrap();
        for line in trace.lines() {
            assert!(
                line.starts_with('{') && line.ends_with('}'),
                "every relocated trace.jsonl line is a complete JSON object: {line:?}",
            );
        }
        assert!(
            trace.contains("\"kind\":\"cmd\""),
            "the faulted body's nodes reached the relocated trace.jsonl: {trace}",
        );
        assert!(
            !dir.path().join("tmp").exists(),
            "nothing is left behind in temp",
        );
    }

    /// The `CallerPrepared` vendor path ignores an ephemeral base entirely — the
    /// dir the trigger prepared is used verbatim, and is neither reaped nor relocated
    /// afterwards, even with `persist_runs false` **and** an ephemeral base both set (the
    /// wiring never sets the latter for such a service; this pins the runner's own gate).
    /// Redirect the mint without gating on the policy and a card-board service's run tree
    /// moves into temp with no reap and no relocation at all.
    #[test]
    fn an_ephemeral_base_is_ignored_on_the_caller_prepared_path() {
        let dir = TempDir::new().unwrap();
        let trace_sink = Arc::new(JsonlTraceSink::new());
        let runner = ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: shell_body(r#"printf x > "$AFKD_SCRATCH_DIR/proof""#),
                workflows: Vec::new(),
                agents: Vec::new(),
                env: Vec::new(),
            },
            ScratchPolicy::CallerPrepared,
            LinePrefix::plain("selfdev"),
        )
        .with_persist_runs(false)
        .with_ephemeral_scratch_root(Some(dir.path().join("tmp")))
        .with_run_log(Some(Arc::new(RunFileTee::new(
            Arc::new(afkd_engine::logclock::EpochLogClock),
            afkd_engine::testutil::RecordingSink::shared(),
        ))))
        .with_trace_sink(Some(Arc::clone(&trace_sink)));

        // The dir the vendor trigger minted and owns.
        let vendor = dir.path().join("260722-141802-card-IZBI0GeQ-1");
        std::fs::create_dir_all(&vendor).unwrap();
        let handle = afkd_engine::trace::TraceHandle::new(
            Arc::clone(&trace_sink) as Arc<dyn afkd_engine::trace::TraceSink>,
            "selfdev",
            fixed_clock(),
        );
        let ctx = RunContext::new(dir.path(), &vendor, RunToken::new("card-IZBI0GeQ-1"))
            .with_trace(handle);

        assert_eq!(runner.run_once(&ctx), Signal::Proceed);
        assert_eq!(
            std::fs::read_to_string(vendor.join("proof")).unwrap(),
            "x",
            "the run ran in the dir the vendor prepared, not under the ephemeral base",
        );
        assert!(
            vendor.is_dir(),
            "and that dir is left alone — neither reaped nor relocated",
        );
        assert!(
            !dir.path().join("tmp").exists(),
            "the ephemeral base was never touched on the caller-prepared path",
        );
        // The run files open only on the keyless path: the vendor path owns its own
        // dir-mint seam, so even with a tee and a trace sink wired nothing opens here.
        for file in [RUN_LOG_FILE, TRACE_FILE] {
            assert!(
                !vendor.join(file).exists(),
                "{file} opened on the vendor path"
            );
        }
    }

    /// ADR-0026: a run registers its run token in the shared [`ActiveRuns`] registry for
    /// exactly the run's extent — present while a child could be live (so a Force can find
    /// and kill it), cleared once the run ends. Drive a `run_cmd` that blocks on a marker
    /// file on its own thread: while it blocks, the service's token is registered under the
    /// keyless run id; once the marker releases it and the run returns, the guard's drop
    /// has deregistered it.
    #[test]
    fn a_run_registers_its_run_token_for_its_extent() {
        let dir = TempDir::new().unwrap();
        let release = dir.path().join("release");
        let active_runs = ActiveRuns::new();
        let runner = ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: Body::default(),
                workflows: Vec::new(),
                agents: Vec::new(),
                env: Vec::new(),
            },
            ScratchPolicy::PerRunSubdir { manual: false },
            LinePrefix::plain("svc"),
        )
        .with_naming_clock(fixed_clock())
        .with_active_runs(Arc::clone(&active_runs));

        // A `run_cmd` that spins until the marker file appears — a deterministic barrier
        // that holds the run (and thus its registration) open while we observe it.
        let body = shell_body(&format!(
            "while [ ! -f {} ]; do sleep 0.01; done",
            release.display()
        ));
        let base = base_in(&dir).with_service("svc");

        std::thread::scope(|scope| {
            let handle = scope.spawn(|| runner.run_body(&base, &body));

            // Spin until the token appears (bounded), proving the run registered it.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while active_runs.tokens_for("svc").is_empty() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the in-flight run never registered its run token",
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                active_runs.tokens_for("svc"),
                vec![FIXED_NAME.to_string()],
                "the live run's token is the keyless run id, keyed under its service",
            );

            // Release the barrier; the run returns and its guard deregisters the token.
            std::fs::write(&release, b"go").unwrap();
            assert_eq!(handle.join().unwrap(), Signal::Proceed);
        });

        assert!(
            active_runs.tokens_for("svc").is_empty(),
            "the finished run's token is deregistered on the guard's drop",
        );
    }

    #[test]
    fn run_once_facts_folds_the_agents_confirmed_usage() {
        // The real inner runner (`ServiceRunner`, not a test double) surfaces the run's
        // already-computed aggregate through `run_once_facts`: an `on_trigger` body of
        // two agents whose envelopes confirm turns/cost/tokens folds to their sums, and
        // the outcome is `Proceed`. `duration` stays ZERO here — only the wrapping
        // `ReportingRunner` stamps the run span.
        let dir = TempDir::new().unwrap();
        let mock = RecordingWorker::new();
        mock.push(RunOutcome::Finished {
            turns: Some(2),
            cost: Some(0.05),
            tokens: Some(100),
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        });
        mock.push(RunOutcome::Finished {
            turns: Some(3),
            cost: Some(0.10),
            tokens: Some(250),
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        });
        let agent_step = |prompt: &str| send_stmt("planner", prompt);
        let runner = ServiceRunner::new(
            Arc::new(mock),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: code_body(vec![agent_step("first"), agent_step("second")]),
                workflows: Vec::new(),
                agents: vec![agent("planner")],
                env: Vec::new(),
            },
            ScratchPolicy::PerRunSubdir { manual: false },
            LinePrefix::plain("svc"),
        );
        let facts = runner.run_once_facts(&base_in(&dir));
        assert_eq!(facts.outcome, Signal::Proceed);
        assert!((facts.cost - 0.15).abs() < 1e-9, "cost {}", facts.cost);
        assert_eq!(facts.turns, Some(5));
        assert_eq!(facts.tokens, Some(350));
        assert_eq!(facts.duration, std::time::Duration::ZERO);
    }

    #[test]
    fn skill_prep_stages_a_resolved_skill_flat_under_scratch() {
        // ADR-0017 §4/§6/§8 Revision §1/§2/§3 end to end through the runner: a
        // skill-prep config with a real search root + a scratch-relative staging
        // subdir drives the interpreter to stage the resolved skill FLAT under
        // <scratch>/<subdir>/skills/<flat> when an agent runs — never under the
        // working dir, never `.claude/` (ADR-0019). The per-run scratch dir the
        // runner mints (`<scratch root>/<svc>-0`) is where the plugin lands.
        use std::collections::HashMap;
        let dir = TempDir::new().unwrap();
        // Plant a resolvable skill (its SKILL.md) under a real search root.
        let root = dir.path().join("skills-root");
        std::fs::create_dir_all(root.join("code/review")).unwrap();
        std::fs::write(root.join("code/review/SKILL.md"), "do review").unwrap();

        let mock = RecordingWorker::new();
        mock.push(RunOutcome::finished());
        let mut subdirs = HashMap::new();
        subdirs.insert("test-worker".to_string(), PathBuf::from("plugin"));
        let skill_prep = SkillPrep::new(vec![root.clone()], subdirs);

        let mut planner = agent("planner");
        planner.skills = vec!["code/review".into()];
        let runner = ServiceRunner::new(
            Arc::new(mock),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: code_body(vec![send_stmt("planner", "go")]),
                workflows: Vec::new(),
                agents: vec![planner],
                env: Vec::new(),
            },
            ScratchPolicy::PerRunSubdir { manual: false },
            LinePrefix::plain("svc"),
        )
        .with_skill_prep(skill_prep)
        .with_naming_clock(fixed_clock());
        assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);
        // The resolved skill was staged (as a unit) FLAT under the per-run scratch
        // dir's plugin subdir, with the namespaced name flattened (`/` → `-`).
        let staged = dir
            .path()
            .join(format!("scratch/{FIXED_NAME}/plugin/skills/code-review"));
        assert!(staged.exists(), "expected staged skill at {staged:?}");
        // Nothing was written under the working dir.
        assert!(!dir.path().join(".claude/skills/code/review").exists());
    }

    #[test]
    fn context_for_builds_each_runs_context() {
        use afkd_engine::payload::Payload;
        // Every run's context, over every scratch policy: the `PerRunSubdir` arms (the
        // interval/daily/hourly/monthly/fswatch path, and the manual `t` trigger) rebuild
        // a FRESH `RunContext`, so anything set before the policy match would be dropped
        // there, and `CallerPrepared` is the vendor path. The resolved `service_env`
        // baseline merges in and wins a clash with a wiring-injected base var;
        // `AFKD_SCRATCH_DIR` reaches the child (ADR-0050 §5) and afkd's real path wins a
        // user's `env { AFKD_SCRATCH_DIR … }`, so a config can never repoint the agent at
        // a directory afkd never made; and `work_dir` and an `env` value naming a
        // run-context key late-bind against THIS run's own context map — built from the
        // minted scratch dir, not the child env, so that override cannot move them either.
        let binding = |name: &str, value: &str| EnvBinding {
            name: name.into(),
            value: value.into(),
            line: 0,
        };
        let env = vec![
            binding("SVC", "base-val"),
            binding("CLASH", "svc-wins"),
            binding("OUT", "@{run:scratch_dir}/out"),
            binding("RUN_ID", "@{run:name}"),
            binding(ENV_SCRATCH_DIR, "/tmp/bogus"),
        ];
        let payload = Payload::Changes(vec!["docs/日本.md".into(), "src/a b.rs".into()]);
        // (label, policy, the scratch dir under the base's `scratch` root — `None` for
        // the base's own, verbatim). A manual run puts `m` in the attempt slot (§6a).
        let cases = [
            (
                "interval",
                ScratchPolicy::PerRunSubdir { manual: false },
                Some(FIXED_NAME.to_string()),
            ),
            (
                "manual",
                ScratchPolicy::PerRunSubdir { manual: true },
                Some(format!("{FIXED_NAME}-m")),
            ),
            ("caller-prepared", ScratchPolicy::CallerPrepared, None),
        ];
        for (label, scratch_policy, leaf) in cases {
            let dir = TempDir::new().unwrap();
            let mut base = base_in(&dir).with_payload(payload.clone());
            base.extra_env.insert("CLASH".into(), "base-loses".into());
            base.extra_env.insert("BASE_ONLY".into(), "kept".into());
            base.working_dir = PathBuf::from("@{run:scratch_dir}/work-@{run:name}");
            let runner = ServiceRunner::new(
                Arc::new(RecordingWorker::new()),
                ChildProcessGroups::new(),
                dir.path(),
                ServiceDef {
                    on_trigger: Body::default(),
                    workflows: Vec::new(),
                    agents: Vec::new(),
                    env: env.clone(),
                },
                scratch_policy,
                LinePrefix::plain("svc"),
            )
            .with_naming_clock(fixed_clock());
            let ctx = runner.context_for(&base).unwrap();

            let expected = match &leaf {
                Some(leaf) => base.scratch_dir.join(leaf),
                None => base.scratch_dir.clone(),
            };
            assert_eq!(ctx.scratch_dir, expected, "{label}");
            let scratch = ctx.scratch_dir.to_string_lossy().into_owned();
            let name = ctx
                .scratch_dir
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let env = |key: &str| ctx.extra_env.get(key).map(String::as_str);
            assert_eq!(
                (env("SVC"), env("CLASH"), env("BASE_ONLY")),
                (Some("base-val"), Some("svc-wins"), Some("kept")),
                "{label}"
            );
            assert_eq!(env(ENV_SCRATCH_DIR), Some(scratch.as_str()), "{label}");
            assert_eq!(env("OUT"), Some(format!("{scratch}/out").as_str()));
            assert_eq!(env("RUN_ID"), Some(name.as_str()), "{label}");
            assert_eq!(
                ctx.working_dir,
                PathBuf::from(format!("{scratch}/work-{name}"))
            );
            for value in ctx.extra_env.values() {
                assert!(!value.contains("@{run:"), "literal survived: {value}");
            }
            // What the trigger passes its run slots (lang-v2 §12.6) reaches the run too.
            assert_eq!(ctx.payload.as_ref(), Some(&payload), "{label}");
        }
    }

    #[test]
    fn a_rebuilt_context_carries_the_report_and_control_handles() {
        // §2f (B1) and ADR-0052 §5/§6: a real PerRunSubdir run (the interval/daily/
        // hourly/fswatch path) rebuilds its context, so the supervisor-stamped report
        // handle, control handle and service name must be carried through it — or every
        // breadcrumb is a silent no-op under those triggers, and every per-service
        // lifecycle verb holds a detached handle and an unresolvable `self`. The send's
        // breadcrumb reaches the recorder, and `daemon.stop(self)` arrives on the channel
        // as `Stop("svc")`, sent when the code ends.
        use afkd_engine::control::{control_channel, ControlHandle, ServiceControl};
        use afkd_engine::testutil::RecordingReporter;

        let dir = TempDir::new().unwrap();
        let mock = RecordingWorker::new();
        mock.push(RunOutcome::finished());
        let stop_self = call_stmt(
            "daemon",
            "stop",
            vec![afkd_lang::ir::Arg {
                name: None,
                value: afkd_lang::ir::Expr::SelfRef,
            }],
        );
        let runner = ServiceRunner::new(
            Arc::new(mock),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: code_body(vec![send_stmt("coder", "go"), stop_self]),
                workflows: Vec::new(),
                agents: vec![agent("coder")],
                env: Vec::new(),
            },
            ScratchPolicy::PerRunSubdir { manual: false },
            LinePrefix::plain("svc"),
        );
        let rec = RecordingReporter::shared();
        let (tx, rx) = control_channel();
        let base = base_in(&dir)
            .with_report(rec.handle("svc"))
            .with_control(ControlHandle::new(tx))
            .with_service("svc");
        assert_eq!(runner.run_once(&base), Signal::Proceed);
        assert_eq!(rec.snapshot(), vec!["step:svc:▶ coder".to_string()]);
        let sent: Vec<ServiceControl> = rx.try_iter().map(|req| req.command).collect();
        assert!(
            matches!(sent.as_slice(), [ServiceControl::Stop(name)] if name == "svc"),
            "expected one Stop(\"svc\") through the rebuilt context, got {sent:?}"
        );
    }

    #[test]
    fn narration_reaches_the_sink_on_every_trigger() {
        // A `run_cmd`'s start + exit narration rides the command runner's
        // per-service sink — the field that streams child output — and the
        // interpreter's tagged step narration the channel `with_narration` stamps, so
        // both cover EVERY trigger, not just the caller-prepared one: the `PerRunSubdir`
        // arm IS the interval/daily/hourly/fswatch path that rebuilds a fresh context,
        // the one a `ctx.log` route would drop on. Headless wires the same `Arc` sink to
        // the console, so the same lines flow there.
        use afkd_engine::log::LogSink;
        use afkd_engine::testutil::RecordingSink;

        let remove = call_stmt(
            "fs",
            "remove_file",
            vec![
                afkd_lang::ir::Arg {
                    name: None,
                    value: afkd_lang::ir::Expr::Value(afkd_lang::Value::Str(
                        "absent — 不在.lock".into(),
                    )),
                },
                afkd_lang::ir::Arg {
                    name: Some("force".into()),
                    value: afkd_lang::ir::Expr::Value(afkd_lang::Value::Bool(true)),
                },
            ],
        );
        for (label, scratch) in [
            ("per-run", ScratchPolicy::PerRunSubdir { manual: false }),
            ("caller-prepared", ScratchPolicy::CallerPrepared),
        ] {
            let dir = TempDir::new().unwrap();
            let captured = RecordingSink::shared();
            let sink = Arc::clone(&captured) as Arc<dyn LogSink>;
            let runner = ServiceRunner::new(
                Arc::new(RecordingWorker::new()),
                ChildProcessGroups::new(),
                dir.path(),
                ServiceDef {
                    on_trigger: code_body(vec![shell_stmt("true"), remove.clone()]),
                    workflows: Vec::new(),
                    agents: Vec::new(),
                    env: Vec::new(),
                },
                scratch,
                LinePrefix::plain("svc"),
            )
            .with_sink(Arc::clone(&sink))
            .with_narration(Some(afkd_engine::log::CapturedOutput {
                sink,
                prefix: Arc::from(&b"[svc] "[..]),
                node: None,
            }));
            assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);
            let lines = captured.texts();
            for text in [
                "run_cmd: true",
                "exit 0",
                "[RUN] delete_file absent — 不在.lock",
                "[OK] delete_file absent — 不在.lock (absent)",
            ] {
                assert!(
                    lines.iter().any(|l| l.contains(text)),
                    "{label}: {text}: {lines:?}"
                );
            }
        }
    }

    #[test]
    fn a_packaged_service_cuts_a_real_worktree_and_runs_its_body() {
        // The builder threads the service name into the worktree adapter, so a packaged
        // service's branch is `afkd/run/<pkg.name>/<token>` — the segment that keeps two
        // services sharing a `work_dir` from resetting each other's checkout — and git
        // accepts the dotted segment. Driven through the REAL runner + interpreter over a
        // real temp git repo — a mock would accept a ref git refuses — for an instance
        // copy of a packaged name. The body is a real `$` line whose stdout is the copy's
        // own HEAD branch, so one assertion proves the body ran, that it ran INSIDE the
        // worktree copy, and that git accepted the ref.
        let name = "selfdev.develop.1";
        let dir = TempDir::new().unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(dir.path().join("seed.txt"), "seed").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "seed"]);

        let captured = afkd_engine::testutil::RecordingSink::shared();
        let sink: Arc<dyn afkd_engine::log::LogSink> = captured.clone();
        let runner = ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: code_body(vec![worktree_stmt(
                    "main",
                    vec![shell_stmt("git rev-parse --abbrev-ref HEAD")],
                )]),
                workflows: Vec::new(),
                agents: Vec::new(),
                env: Vec::new(),
            },
            ScratchPolicy::PerRunSubdir { manual: false },
            LinePrefix::plain("svc"),
        )
        .with_naming_clock(fixed_clock())
        .with_sink(Arc::clone(&sink))
        .with_output_sink(Arc::clone(&sink))
        .with_narration(Some(afkd_engine::log::CapturedOutput {
            sink: Arc::clone(&sink),
            prefix: Arc::from(&b"[svc] "[..]),
            node: None,
        }))
        .with_worktree_namespace(name);
        // A refused ref would be `Signal::Fault`: the create error becomes a fault.
        assert_eq!(
            runner.run_once(&base_in(&dir)),
            Signal::Proceed,
            "{name} runs clean"
        );

        let branch = format!("afkd/run/{name}/{FIXED_NAME}");
        let lines = captured.texts();
        assert!(
            lines
                .iter()
                .any(|l| l.contains(&format!("git worktree add --force -B {branch}"))),
            "{name}: the add narrates the service's branch: {lines:?}"
        );
        // The body ran, inside the copy, on that very branch.
        assert!(
            lines.iter().any(|l| l.trim_end().ends_with(&branch)),
            "{name}: the body's `rev-parse HEAD` printed {branch}: {lines:?}"
        );
    }

    // ---- v2 code, from source to a real `/bin/sh` (lang-v2 §7.11, §14.1) ----

    /// No plugin is installed, so none has a schema.
    struct NoPlugins;
    impl afkd_lang::Schemas for NoPlugins {
        fn plugin(&self, _: &str) -> Option<&afkd_lang::PluginSchema> {
            None
        }
        fn has_skill(&self, _: &str) -> bool {
            false
        }
    }

    /// A runner over service `site` of the v2 `daemon.afkd` `src`, run in `work`.
    fn v2_runner(work: &TempDir, src: &str) -> ServiceRunner {
        site_runner(work, &v2_config(src))
    }

    /// The v2 `daemon.afkd` `src`: loaded, checked, built and lowered for real.
    fn v2_config(src: &str) -> afkd_lang::Config {
        let conf = TempDir::new().unwrap();
        std::fs::write(conf.path().join("daemon.afkd"), src).unwrap();
        let env = |_: &str| None;
        let load = afkd_lang::LoadOptions { installed: &[] };
        let program = afkd_lang::load(&conf.path().join("daemon.afkd"), &load);
        let resolve = afkd_lang::ResolveOptions {
            installed: &[],
            env: &env,
        };
        let resolved = afkd_lang::resolve(&program, &resolve);
        let opts = afkd_lang::CheckOptions {
            installed: &[],
            schemas: &NoPlugins,
            env: &env,
        };
        let checked = afkd_lang::check(&program, &resolved, &opts);
        let ir = afkd_lang::build(&program, &resolved, &checked, &opts).unwrap_or_else(|errors| {
            let rendered: String = errors
                .iter()
                .map(|d| d.diagnostic.render(program.source(d.file)))
                .collect();
            panic!("the program did not build:\n{rendered}")
        });
        afkd_lang::lower(&ir).unwrap()
    }

    /// A runner over service `site` of the lowered `config`, run in `work`.
    fn site_runner(work: &TempDir, config: &afkd_lang::Config) -> ServiceRunner {
        let site = config.services.iter().find(|s| s.name == "site").unwrap();
        ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            work.path(),
            ServiceDef {
                on_trigger: Body::new(site.on_trigger.clone()),
                workflows: config.workflows.clone(),
                agents: Vec::new(),
                env: Vec::new(),
            },
            ScratchPolicy::PerRunSubdir { manual: false },
            LinePrefix::plain("site"),
        )
    }

    /// `daemon.afkd` whose service `site` runs `body` on each run, with the std imports
    /// `body` uses on its first line.
    fn v2_site(body: &str) -> String {
        let mut imports = vec!["core", "core:manual"];
        for (path, uses) in [
            ("core:env", ["env."].as_slice()),
            ("core:fs", &["fs."]),
            ("core:git", &["git."]),
        ] {
            if uses.iter().any(|u| body.contains(u)) {
                imports.push(path);
            }
        }
        let imports: Vec<String> = imports.iter().map(|p| format!("import \"{p}\"")).collect();
        let imports = imports.join("; ");
        let body: String = body.lines().map(|l| format!("    {l}\n")).collect();
        format!(
            "{imports}\n\nsite :: service(manual) {{\n  on_run(run: core.Run) {{\n{body}  }}\n}}\n"
        )
    }

    /// What one run of a v2 `site` running `body` left behind: how it ended, its run
    /// dir's `trace.jsonl` (`None` when it wrote none) and `run.log`, and the lines the
    /// console saw. Wired as the daemon wires a service: one tee to the console and the
    /// run's `run.log` INSIDE its run dir, the run's trace through the per-run
    /// `trace.jsonl` sink beside it.
    fn v2_recorded(body: &str) -> (Signal, Option<String>, String, Vec<String>) {
        use afkd_engine::log::{LogSink, RunFileTee};

        let work = TempDir::new().unwrap();
        let console = afkd_engine::testutil::RecordingSink::shared();
        let tee = Arc::new(RunFileTee::new(
            fixed_clock(),
            Arc::clone(&console) as Arc<dyn LogSink>,
        ));
        let sink = Arc::clone(&tee) as Arc<dyn LogSink>;
        let trace_sink = Arc::new(JsonlTraceSink::new());
        let runner = v2_runner(&work, &v2_site(body))
            .with_naming_clock(fixed_clock())
            .with_sink(Arc::clone(&sink))
            .with_narration(Some(afkd_engine::log::CapturedOutput {
                sink: Arc::clone(&sink),
                prefix: Arc::from(&b"[site] "[..]),
                node: None,
            }))
            .with_run_log(Some(Arc::clone(&tee)))
            .with_trace_sink(Some(Arc::clone(&trace_sink)));
        let handle = afkd_engine::trace::TraceHandle::new(
            Arc::clone(&trace_sink) as Arc<dyn afkd_engine::trace::TraceSink>,
            "site",
            fixed_clock(),
        );
        let signal = runner.run_once(&base_in(&work).with_trace(handle));
        let run_dir = work.path().join(format!("scratch/{FIXED_NAME}"));
        let trace = std::fs::read_to_string(run_dir.join(TRACE_FILE)).ok();
        let log = std::fs::read_to_string(run_dir.join(RUN_LOG_FILE)).unwrap();
        // The tee is cleared at run end: a later line does not reach the closed file.
        sink.write_line(afkd_engine::log::LogStream::Stdout, b"[site] after\n");
        assert_eq!(
            std::fs::read_to_string(run_dir.join(RUN_LOG_FILE)).unwrap(),
            log
        );
        (signal, trace, log, console.trimmed())
    }

    /// The `trace.jsonl` lines that open a root `lifecycle` node and close one failed.
    fn failed_lifecycle_roots(trace: &str) -> (Vec<&str>, Vec<&str>) {
        let opened = trace
            .lines()
            .filter(|l| l.contains("\"kind\":\"lifecycle\"") && l.contains("\"parent\":null"))
            .collect();
        let failed = trace
            .lines()
            .filter(|l| l.contains("\"status\":\"failed\""))
            .collect();
        (opened, failed)
    }

    #[test]
    fn a_v2_runs_disk_record_matches_how_it_ended() {
        // (body, how the fault's reason ends — `None` for a clean run, what the trace
        // holds — `None` for none at all — and what `run.log` holds). The runner brackets
        // a run with its beginning and its end — the outcome, the wall time — around its
        // nodes, but the records ride the sink's lazy open and never force it.
        type Case<'a> = (
            &'a str,
            Option<&'a str>,
            Option<(&'a str, &'a str, Option<&'a str>)>,
            &'a [&'a str],
        );
        let cases: [Case; 4] = [
            // The card's `plain`: a run that steps, then `fail`s, records the fault beside
            // the step that went well, and says why on the console and in `run.log`.
            (
                "$ echo before\nfail(\"boom — 失敗 ✗\")",
                Some("daemon.afkd:6: boom — 失敗 ✗"),
                Some(("failed", "\"label\":\"echo before\"", None)),
                &[],
            ),
            (
                "x := \"部署\"\nif x == \"\" {\n  $ echo never\n}",
                None,
                None,
                &[],
            ),
            // The card's `nested`: a run that faults before its first step still leaves
            // the trace that makes it a run.
            (
                "x := \"a\"\nif x != \"\" {\n  fail(\"boom in if\")\n}\n$ echo not reached",
                Some(": boom in if"),
                Some(("failed", "\"kind\":\"lifecycle\"", Some("not reached"))),
                &[],
            ),
            // A clean run's trace sits beside its `run.log`, which the tee stamps.
            (
                "$ echo ok 日本",
                None,
                Some(("ok", "\"kind\":\"cmd\"", None)),
                &["run_cmd: echo ok 日本", "260626 17:42:09"],
            ),
        ];
        for (body, fault, traced, logged) in cases {
            let (signal, trace, log, console) = v2_recorded(body);
            match fault {
                Some(suffix) => {
                    let Signal::Fault(reason) = &signal else {
                        panic!("{body}: the run did not fault: {signal:?}");
                    };
                    assert!(reason.ends_with(suffix), "{reason}");
                    let trace = trace.as_deref().expect("a faulted run leaves a trace");
                    let (opened, failed) = failed_lifecycle_roots(trace);
                    assert_eq!((opened.len(), failed.len()), (1, 1), "{trace}");
                    let message = suffix.rsplit(": ").next().unwrap();
                    assert!(opened[0].contains(message), "{trace}");
                    let line = format!("[site] [fail] {reason}");
                    assert!(
                        log.lines().any(|l| l.trim_end().ends_with(&line)),
                        "`run.log` names the reason: {log}"
                    );
                    assert!(console.contains(&line), "the console names it: {console:?}");
                }
                None => assert_eq!(signal, Signal::Proceed, "{body}"),
            }
            match traced {
                Some((outcome, holds, lacks)) => {
                    let trace = trace.expect("the run wrote its trace");
                    let lines: Vec<&str> = trace.lines().collect();
                    assert_eq!(lines[0], "{\"ev\":\"began\"}", "{trace}");
                    let ended =
                        format!("{{\"ev\":\"ended\",\"outcome\":\"{outcome}\",\"elapsed_ms\":");
                    assert!(lines[lines.len() - 1].starts_with(&ended), "{trace}");
                    assert!(trace.contains(holds), "{trace}");
                    if let Some(lacks) = lacks {
                        assert!(!trace.contains(lacks), "{trace}");
                    }
                }
                None => assert_eq!(trace, None, "{body}: the bracket minted a file"),
            }
            for text in logged {
                assert!(log.contains(text), "{text}: {log}");
            }
        }
    }

    /// `daemon.afkd` declaring the lane `heavy` at `capacity`, whose service `site` widens
    /// it to 5 and resets it, failing on a reset error.
    fn resetting_site(capacity: usize) -> String {
        format!(
            "import \"core\"; import \"core:daemon\"; import \"core:manual\"\n\n\
             heavy :: queue {{ capacity {capacity} }}\n\n\
             site :: service(manual) {{\n  queue heavy\n\n  on_run(run: core.Run) {{\n    \
             _ = daemon.set_capacity(heavy, 5)\n    \
             r := daemon.reset_capacity(heavy)\n    \
             if r != nil {{\n      fail(r.message)\n    }}\n  }}\n}}\n"
        )
    }

    #[test]
    fn reset_capacity_restores_the_declared_capacity_on_both_entries() {
        use afkd_engine::testutil::{RecordingReporter, RecordingSink};

        let config = v2_config(&resetting_site(2));
        let queues = QueueRegistry::new();
        let wired = |work: &TempDir, narration: &Arc<RecordingSink>, trace: &Arc<_>| {
            site_runner(work, &config)
                .with_queues(Arc::clone(&queues))
                .with_naming_clock(fixed_clock())
                .with_narration(Some(afkd_engine::log::CapturedOutput {
                    sink: Arc::clone(narration) as Arc<dyn afkd_engine::log::LogSink>,
                    prefix: Arc::from(&b"[site] "[..]),
                    node: None,
                }))
                .with_trace_sink(Some(Arc::clone(trace)))
        };
        let based = |work: &TempDir, trace: &Arc<JsonlTraceSink>, rec: &Arc<RecordingReporter>| {
            let handle = afkd_engine::trace::TraceHandle::new(
                Arc::clone(trace) as Arc<dyn afkd_engine::trace::TraceSink>,
                "site",
                fixed_clock(),
            );
            base_in(work)
                .with_trace(handle)
                .with_report(rec.handle("site"))
        };
        let lane_lines = |narration: &RecordingSink| -> Vec<String> {
            narration
                .trimmed()
                .into_iter()
                .filter(|l| l.contains("afkd_queue"))
                .collect()
        };
        let requests = |rec: &RecordingReporter| -> Vec<String> {
            rec.snapshot()
                .into_iter()
                .filter(|e| e.starts_with("queue_capacity_requested:"))
                .collect()
        };
        let widened_then_reset = |declared: usize| {
            vec![
                "[site] [OK] afkd_queue heavy (capacity 5)".to_string(),
                format!("[site] [OK] afkd_queue heavy (capacity {declared})"),
            ]
        };

        // The run entry. The boot apply lands after the build, as `build_first` orders it.
        let work = TempDir::new().unwrap();
        let narration = RecordingSink::shared();
        let trace = Arc::new(JsonlTraceSink::new());
        let rec = RecordingReporter::shared();
        let runner = wired(&work, &narration, &trace);
        queues.apply_capacity(&config.queues);
        assert_eq!(
            runner.run_once(&based(&work, &trace, &rec)),
            Signal::Proceed
        );
        assert_eq!(lane_lines(&narration), widened_then_reset(2));
        assert_eq!(
            requests(&rec),
            [
                "queue_capacity_requested:site:heavy:5",
                "queue_capacity_requested:site:heavy:2",
            ]
        );
        let written = std::fs::read_to_string(
            work.path()
                .join(format!("scratch/{FIXED_NAME}/{TRACE_FILE}")),
        )
        .unwrap();
        let lanes: Vec<&str> = written
            .lines()
            .filter(|l| l.contains("\"ev\":\"opened\""))
            .filter(|l| l.contains("\"kind\":\"lifecycle\""))
            .filter(|l| l.contains("\"label\":\"afkd_queue heavy\""))
            .collect();
        assert_eq!(lanes.len(), 2, "{written}");
        assert!(lanes[1].contains("\"detail\":\"capacity 2\""), "{written}");

        // The `init`/`cleanup` entry runs the same code through its own interpreter.
        let site = config.services.iter().find(|s| s.name == "site").unwrap();
        let body = Body::new(site.on_trigger.clone());
        let work = TempDir::new().unwrap();
        let narration = RecordingSink::shared();
        let rec = RecordingReporter::shared();
        let runner = wired(&work, &narration, &trace);
        assert_eq!(
            runner.run_body(&based(&work, &trace, &rec), &body),
            Signal::Proceed
        );
        assert_eq!(lane_lines(&narration), widened_then_reset(2));
        assert_eq!(
            requests(&rec).last().map(String::as_str),
            Some("queue_capacity_requested:site:heavy:2")
        );

        // A reload that only edits the capacity keeps this runner; its next run restores the
        // reload's capacity, not the one it was built under.
        queues.apply_capacity(&v2_config(&resetting_site(3)).queues);
        let narration_before = lane_lines(&narration).len();
        assert_eq!(
            runner.run_once(&based(&work, &trace, &rec)),
            Signal::Proceed
        );
        assert_eq!(
            lane_lines(&narration)[narration_before..],
            widened_then_reset(3)
        );
    }

    /// §7.7 over real processes: the first failing branch's running sibling, a real
    /// `sh` group, is sent SIGTERM (its trap records it) long before its own 30s is up,
    /// and the statement fails with the failing branch's fault. The overlay the
    /// enclosing `with env.vars` set is in the sibling's environment.
    #[test]
    fn a_failing_branch_terminates_its_running_sibling() {
        let work = TempDir::new().unwrap();
        let body = r#"with env.vars({ GREETING: "ünï 日本\nzwei" }) {
  parallel {
    $ trap 'printf %s "$GREETING" > terminated; exit 0' TERM; touch started; sleep 30 & wait
    $ while [ ! -f started ]; do sleep 0.02; done; exit 3
  }
}
$ touch never"#;
        let runner = v2_runner(&work, &v2_site(body));
        let started = std::time::Instant::now();
        let signal = runner.run_once(&base_in(&work));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the sibling was waited out: {:?}",
            started.elapsed()
        );
        let Signal::Fault(reason) = signal else {
            panic!("a failing branch must fail the run: {signal:?}");
        };
        assert!(
            reason.ends_with(
                ": command failed: while [ ! -f started ]; do sleep 0.02; done; exit 3 (exit status 3)"
            ),
            "{reason}"
        );
        assert_eq!(
            std::fs::read_to_string(work.path().join("terminated")).unwrap(),
            "ünï 日本\nzwei"
        );
        assert!(!work.path().join("never").exists());
    }
}
